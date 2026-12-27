//! Host status and shutdown shared by foreground and managed hosts.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub enum State {
    #[default]
    Stopped,
    Starting,
    Waiting(String),
    Ready(String),
    Busy(String),
    Blocked(String),
}

impl State {
    pub fn active(&self) -> bool {
        !matches!(self, Self::Stopped)
    }
}

/// How often the background power service looks at its program file for an update.
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
pub(crate) const LOOK_EVERY: std::time::Duration = std::time::Duration::from_secs(30);

pub async fn shutdown_signal() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = term.recv() => {},
                _ = tokio::signal::ctrl_c() => {},
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

mod control;

/// Builds a macOS LaunchAgent property list for an interactive user session.
///
/// `ProcessType = Interactive` disables App Nap / background timer coalescing
/// so macOS does not throttle video capture or frame pacing during gameplay.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn launch_agent_plist(
    label: &str,
    exe: &std::path::Path,
    args: &[&str],
    log: &std::path::Path,
) -> anyhow::Result<String> {
    use anyhow::{Context, ensure};

    let exe = exe
        .to_str()
        .context("installation path must be valid UTF-8")?;
    let log = log.to_str().context("log path must be valid UTF-8")?;
    ensure!(
        !exe.contains(['\n', '\r']) && !log.contains(['\n', '\r']),
        "invalid startup path"
    );
    let mut program_args = String::new();
    program_args.push_str(&format!("        <string>{}</string>\n", xml_escape(exe)));
    for arg in args {
        program_args.push_str(&format!("        <string>{}</string>\n", xml_escape(arg)));
    }
    Ok(format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
{program_args}    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>LimitLoadToSessionType</key>
    <string>Aqua</string>
    <key>ProcessType</key>
    <string>Interactive</string>
    <key>EnvironmentVariables</key>
    <dict>
        <key>PATH</key>
        <string>/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin</string>
        <key>TAILSCALE_BE_CLI</key>
        <string>1</string>
    </dict>
    <key>StandardOutPath</key>
    <string>{log}</string>
    <key>StandardErrorPath</key>
    <string>{log}</string>
</dict>
</plist>
"#,
        label = xml_escape(label),
        log = xml_escape(log),
    ))
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn xml_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
mod unix;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::*;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::*;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use macos::*;

/// Starts hosting and waits until the host reports `Ready` or `Busy`, or fails
/// immediately with the host's actual error if it becomes `Blocked` or exits.
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
pub async fn start_and_wait_ready() -> anyhow::Result<()> {
    use std::time::{Duration, Instant};

    start().await?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let current = status().await?;
        match current {
            State::Ready(_) | State::Busy(_) => return Ok(()),
            State::Blocked(why) => anyhow::bail!("{why}"),
            State::Stopped => {
                anyhow::bail!("Host exited before becoming ready. See host.log for details.")
            }
            State::Waiting(why) => {
                if Instant::now() >= deadline {
                    anyhow::bail!("Host started but is waiting for Tailscale: {why}");
                }
            }
            State::Starting => {
                if Instant::now() >= deadline {
                    anyhow::bail!(
                        "Host did not finish starting in time. See host.log for details."
                    );
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Remotely enables or disables hosting on another device over Tailscale.
pub async fn request_remote(device: &str, port: u16, enable: bool) -> anyhow::Result<&'static str> {
    use crate::phone::AgentReply;

    let (addr, _) = crate::client::resolve(device, port).await?;
    match crate::phone::request_hosting_agent(addr, enable).await? {
        AgentReply::Accepted => Ok(if enable {
            "Hosting started."
        } else {
            "Hosting stopped."
        }),
        AgentReply::Unreachable => {
            if !enable {
                stop_remote_host(addr).await?;
                return Ok("Hosting stopped.");
            }
            anyhow::bail!(
                "Could not reach Computer Link's background service on {device} (TCP {addr}). \
                 Make sure Computer Link is running or configured there (`cl config` or \
                 `cl power-agent`) and its firewall allows TCP port {port} over Tailscale."
            )
        }
        AgentReply::Unsupported => {
            if !enable {
                stop_remote_host(addr).await?;
                return Ok("Hosting stopped.");
            }
            anyhow::bail!(
                "Computer Link's background service on {device} is running an older version \
                 without remote hosting controls. Update or reopen Computer Link on {device} \
                 (`cl` or `cl config`)."
            )
        }
    }
}

async fn stop_remote_host(addr: std::net::SocketAddr) -> anyhow::Result<()> {
    use std::time::Duration;

    use crate::peer;
    use crate::proto::{Reply, Request};

    match peer::call_tailscale(
        addr,
        Request::StopHosting,
        Duration::from_secs(15),
        b"stop hosting done",
    )
    .await
    {
        Ok(Some(Reply::HostingAccepted)) => Ok(()),
        Ok(Some(Reply::Refused(reason))) => anyhow::bail!("{reason}"),
        _ => anyhow::bail!(
            "No hosting reply from {addr}. Make sure its Computer Link version supports remote \
             hosting controls."
        ),
    }
}

/// Ends the desktop session running on another device over Tailscale,
/// whichever computer is in it. Returns whether a session was running.
pub async fn end_remote_session(device: &str, port: u16) -> anyhow::Result<bool> {
    use std::time::Duration;

    use crate::proto::{Reply, Request};
    use crate::{client, peer};

    let (addr, _) = client::resolve(device, port).await?;
    match peer::call_tailscale(
        addr,
        Request::EndSession,
        Duration::from_secs(15),
        b"end session done",
    )
    .await
    {
        Ok(Some(Reply::SessionEnded(ended))) => Ok(ended),
        Ok(Some(Reply::Refused(reason))) => anyhow::bail!("{reason}"),
        _ => anyhow::bail!(
            "No reply from {device}. Update Computer Link there to disconnect its session from here."
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::launch_agent_plist;
    use std::path::Path;

    #[test]
    fn launch_agent_plist_enables_interactive_mode_and_tailscale_cli() {
        let plist = launch_agent_plist(
            "com.computer-link.host",
            Path::new("/Users/test/Library/Application Support/computer-link/bin/computer-link"),
            &["background-host", "--login"],
            Path::new("/Users/test/Library/Application Support/computer-link/host.log"),
        )
        .unwrap();
        assert!(plist.contains("<key>ProcessType</key>\n    <string>Interactive</string>"));
        assert!(plist.contains("<key>TAILSCALE_BE_CLI</key>\n        <string>1</string>"));
    }
}
