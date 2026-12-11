//! `cl forward`: a port on this computer's loopback address that reaches a
//! server on another computer's, over SSH.

use std::net::{Ipv4Addr, TcpListener};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::net::TcpStream;

use crate::mcp::ssh::Remote;

pub async fn run(
    device: &str,
    remote_port: u16,
    local_port: u16,
    user: Option<String>,
    port: Option<u16>,
) -> Result<()> {
    let remote = Remote::find(device, user, port).await?;
    let local = (Ipv4Addr::LOCALHOST, local_port);
    TcpListener::bind(local).with_context(|| {
        format!(
            "port {local_port} on this computer is in use or not allowed; give another after \
             {remote_port}"
        )
    })?;
    remote.check_forwards().await?;

    let mut ssh = remote.forward(local_port, remote_port);
    ssh.stdin(Stdio::null()).kill_on_drop(true);
    #[cfg(target_os = "linux")]
    // SAFETY: prctl is async-signal-safe. ssh ends with this program, even if
    // it is killed.
    unsafe {
        ssh.pre_exec(|| {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            Ok(())
        });
    }
    let mut child = ssh
        .spawn()
        .context("could not start the OpenSSH client (ssh)")?;
    // Windows ends ssh when this handle closes, however this program ends.
    #[cfg(windows)]
    let job = crate::hosting::Job::new()?;
    #[cfg(windows)]
    if let Some(handle) = child.raw_handle() {
        job.assign_handle(handle)?;
    }

    let opened = async {
        while TcpStream::connect(local).await.is_err() {
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
        println!(
            "127.0.0.1:{local_port} here is now port {remote_port} on {}. Press Ctrl+C to stop.",
            remote.name
        );
        std::future::pending::<()>().await;
    };
    let status = tokio::select! {
        status = child.wait() => status?,
        () = opened => unreachable!("it never ends"),
        stopped = stopped() => {
            stopped?;
            let _ = child.kill().await;
            return Ok(());
        }
    };
    // ssh has said why.
    bail!("the connection to {} ended ({status})", remote.name)
}

/// Waits to be told to stop.
async fn stopped() -> Result<()> {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        let mut terminated = signal(SignalKind::terminate())?;
        tokio::select! {
            _ = terminated.recv() => {}
            result = tokio::signal::ctrl_c() => result?,
        }
    }
    #[cfg(not(unix))]
    tokio::signal::ctrl_c().await?;
    Ok(())
}
