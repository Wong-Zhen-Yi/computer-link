//! `cl forward`: a port on this computer's loopback address that reaches a
//! server on another computer's, over SSH.

use std::net::{Ipv4Addr, TcpListener};
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;
use tokio::process::{Child, ChildStderr};

use crate::mcp::ssh::Remote;

/// How much of what ssh complained about is kept.
const MAX_ERROR: usize = 8 * 1024;

/// `cl forward`: runs until Ctrl+C.
pub async fn run(
    device: &str,
    remote_port: u16,
    local_port: u16,
    user: Option<String>,
    port: Option<u16>,
) -> Result<()> {
    let remote = Remote::find(device, user, port).await?;
    let mut forward = Forward::start(&remote, remote_port, local_port, true).await?;
    let held = async {
        forward.opened().await?;
        println!(
            "127.0.0.1:{local_port} here is now port {remote_port} on {}. Press Ctrl+C to stop.",
            remote.name
        );
        // ssh has said why.
        let status = forward.ended().await?;
        bail!("the connection to {} ended ({status})", remote.name)
    };
    let stopped = async {
        stopped().await?;
        Ok(())
    };
    tokio::select! {
        result = held => result,
        result = stopped => result,
    }
}

/// An open forward. It closes when this is dropped, and on Linux when the
/// thread that started it ends.
pub struct Forward {
    pub device: String,
    local_port: u16,
    ssh: Child,
    complaint: Arc<Mutex<String>>,
    // Windows ends ssh when this handle closes, however this program ends.
    #[cfg(windows)]
    _job: crate::hosting::Job,
}

impl Forward {
    /// Starts ssh. `attended` lets it talk to this program's terminal.
    pub async fn start(
        remote: &Remote,
        remote_port: u16,
        local_port: u16,
        attended: bool,
    ) -> Result<Self> {
        TcpListener::bind((Ipv4Addr::LOCALHOST, local_port)).with_context(|| {
            format!(
                "port {local_port} on this computer is in use or not allowed; choose another \
                 local port"
            )
        })?;
        remote.check_forwards().await?;

        let mut ssh = remote.forward(local_port, remote_port, attended);
        ssh.stdin(Stdio::null()).kill_on_drop(true);
        if !attended {
            ssh.stdout(Stdio::null()).stderr(Stdio::piped());
            #[cfg(windows)]
            ssh.creation_flags(crate::CREATE_NO_WINDOW);
        }
        #[cfg(target_os = "linux")]
        // SAFETY: prctl is async-signal-safe. ssh ends with this program, even
        // if it is killed.
        unsafe {
            ssh.pre_exec(|| {
                libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
                Ok(())
            });
        }
        #[cfg(windows)]
        let job = crate::hosting::Job::new()?;
        let mut ssh = ssh
            .spawn()
            .context("could not start the OpenSSH client (ssh)")?;
        #[cfg(windows)]
        if let Some(handle) = ssh.raw_handle() {
            job.assign_handle(handle)?;
        }
        let complaint = Arc::default();
        if let Some(pipe) = ssh.stderr.take() {
            tokio::spawn(listen(pipe, Arc::clone(&complaint)));
        }
        Ok(Self {
            device: remote.name.clone(),
            local_port,
            ssh,
            complaint,
            #[cfg(windows)]
            _job: job,
        })
    }

    /// Waits until the port here answers.
    pub async fn opened(&mut self) -> Result<()> {
        let answers = async {
            while TcpStream::connect((Ipv4Addr::LOCALHOST, self.local_port))
                .await
                .is_err()
            {
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        };
        let status = tokio::select! {
            () = answers => return Ok(()),
            status = self.ssh.wait() => status?,
        };
        // The last of what it said can still be on its way.
        tokio::time::sleep(Duration::from_millis(100)).await;
        let complaint = self.complaint.lock().unwrap_or_else(|e| e.into_inner());
        match complaint.trim() {
            "" => bail!("the connection to {} ended ({status})", self.device),
            why => bail!("could not connect to {}: {why}", self.device),
        }
    }

    /// Waits for the connection to end.
    pub async fn ended(&mut self) -> Result<ExitStatus> {
        Ok(self.ssh.wait().await?)
    }
}

async fn listen(mut pipe: ChildStderr, kept: Arc<Mutex<String>>) {
    let mut buf = [0; 1024];
    while let Ok(read @ 1..) = pipe.read(&mut buf).await {
        let mut kept = kept.lock().unwrap_or_else(|e| e.into_inner());
        if kept.len() < MAX_ERROR {
            kept.push_str(&String::from_utf8_lossy(&buf[..read]));
        }
    }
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
