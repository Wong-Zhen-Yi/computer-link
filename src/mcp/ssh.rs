use std::net::IpAddr;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, ensure};
use serde::Deserialize;
use serde_json::json;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

use super::Reply;
use crate::tailnet;

pub(super) const DEFAULT_TIMEOUT: u64 = 20;
pub(super) const MAX_TIMEOUT: u64 = 120;
const OUTPUT_LIMIT: usize = 32 * 1024;

#[derive(Deserialize)]
pub(super) struct Args {
    pub(super) device: String,
    pub(super) command: String,
    pub(super) user: Option<String>,
    pub(super) port: Option<u16>,
    pub(super) timeout_seconds: Option<u64>,
}

pub(super) async fn run(args: Args) -> Result<Reply> {
    ensure!(!args.command.trim().is_empty(), "supply a command to run");
    let timeout = args.timeout_seconds.unwrap_or(DEFAULT_TIMEOUT);
    ensure!(
        (1..=MAX_TIMEOUT).contains(&timeout),
        "timeout_seconds must be between 1 and {MAX_TIMEOUT}"
    );
    let port = args.port.map(super::check_port).transpose()?;
    if let Some(user) = &args.user {
        ensure!(
            !user.is_empty()
                && user
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"._@-".contains(&c)),
            "user must contain only letters, digits, periods, underscores, @ or hyphens"
        );
    }
    let status = tailnet::status().await?;
    let (ip, os) = address_and_os(&status, &args.device)?;
    let ip = ip.to_string();
    let command = if os.eq_ignore_ascii_case("windows")
        && super::launch::windows_command_looks_like_gui(&args.command)
    {
        super::launch::windows_interactive_command(&args.command)
    } else {
        args.command
    };
    let mut ssh = Command::new("ssh");
    #[cfg(windows)]
    ssh.creation_flags(crate::CREATE_NO_WINDOW);
    ssh.args([
        "-T",
        "-a",
        "-x",
        "-oBatchMode=yes",
        "-oStrictHostKeyChecking=yes",
        "-oConnectTimeout=5",
        "-oClearAllForwardings=yes",
        "-oControlPath=none",
        "-oForkAfterAuthentication=no",
        "-oPermitLocalCommand=no",
        "-oTunnel=no",
        "-oProxyCommand=none",
        "-oProxyJump=none",
        "-oRemoteCommand=none",
    ])
    .arg(format!("-oHostName={ip}"));
    if let Some(user) = args.user {
        ssh.arg("-l").arg(user);
    }
    if let Some(port) = port {
        ssh.arg("-p").arg(port.to_string());
    }
    // Pass the command as a single argument. SSH hands it to the remote shell.
    ssh.args(["--", &ip, &command]);

    let (status, (stdout, stdout_truncated), (stderr, stderr_truncated)) =
        tokio::time::timeout(Duration::from_secs(timeout), capture(&mut ssh))
            .await
            .with_context(|| {
                format!("SSH timed out after {timeout} s. The remote command may still be running.")
            })??;
    Ok(Reply {
        text: serde_json::to_string_pretty(&json!({
            "exit_code": status.code(),
            "stdout": stdout,
            "stderr": stderr,
            "stdout_truncated": stdout_truncated,
            "stderr_truncated": stderr_truncated,
        }))?,
        failed: !status.success(),
    })
}

fn address_and_os(status: &tailnet::Status, device: &str) -> Result<(IpAddr, String)> {
    let device = device.trim().trim_end_matches('.');
    ensure!(!device.is_empty(), "supply a device from list_devices");
    let requested_ip = device.parse::<IpAddr>().ok();
    let mut matches = status.hosts().filter(|node| match requested_ip {
        Some(ip) => node.tailscale_ips.contains(&ip),
        None => node.matches_name(device),
    });
    let node = matches.next().with_context(|| {
        format!("no owned Tailscale computer matches `{device}`; use list_devices")
    })?;
    ensure!(
        matches.next().is_none(),
        "multiple computers match `{device}`; use a MagicDNS name or Tailscale IP"
    );
    let ip = requested_ip.or_else(|| {
        node.ipv4()
            .into_iter()
            .chain(node.tailscale_ips.iter().copied())
            .find(|&ip| tailnet::is_tailnet_ip(ip))
    });
    let ip = ip
        .filter(|&ip| tailnet::is_tailnet_ip(ip))
        .with_context(|| format!("{device} has no usable Tailscale address"))?;
    Ok((ip, node.os.clone()))
}

type Captured = (String, bool);

async fn capture(command: &mut Command) -> Result<(ExitStatus, Captured, Captured)> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("could not start the OpenSSH client (ssh)")?;
    let stdout = child.stdout.take().expect("stdout is piped");
    let stderr = child.stderr.take().expect("stderr is piped");
    tokio::try_join!(child.wait(), read_output(stdout), read_output(stderr))
        .context("could not collect SSH command output")
}

async fn read_output(mut pipe: impl AsyncRead + Unpin) -> std::io::Result<Captured> {
    let mut retained = Vec::new();
    let mut truncated = false;
    let mut buf = [0; 8192];
    loop {
        let read = pipe.read(&mut buf).await?;
        if read == 0 {
            return Ok((String::from_utf8_lossy(&retained).into_owned(), truncated));
        }
        // Keep draining even after the cap, so the child never blocks on a full pipe.
        let keep = read.min(OUTPUT_LIMIT - retained.len());
        retained.extend_from_slice(&buf[..keep]);
        truncated |= keep < read;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_owned_untagged_computers_resolve() {
        let status: tailnet::Status = serde_json::from_value(json!({
            "Self": { "UserID": 7, "TailscaleIPs": ["100.64.0.1"] },
            "Peer": {
                "own": { "UserID": 7, "HostName": "pc", "DNSName": "pc.tail.ts.net.",
                         "TailscaleIPs": ["100.64.0.2", "fd7a:115c:a1e0::2"] },
                "another": { "UserID": 8, "HostName": "another", "TailscaleIPs": ["100.64.0.3"] },
                "tagged": { "UserID": 7, "HostName": "tagged", "Tags": ["tag:server"] },
            }
        }))
        .unwrap();
        assert_eq!(
            address_and_os(&status, "PC.tail.ts.net.")
                .unwrap()
                .0
                .to_string(),
            "100.64.0.2"
        );
        assert_eq!(
            address_and_os(&status, "fd7a:115c:a1e0::2")
                .unwrap()
                .0
                .to_string(),
            "fd7a:115c:a1e0::2"
        );
        for device in ["100.64.0.1", "100.64.0.3", "tagged", "192.168.1.1"] {
            assert!(address_and_os(&status, device).is_err(), "{device}");
        }
    }

    #[tokio::test]
    async fn output_truncation_counts_only_discarded_bytes() {
        let input = vec![b'x'; OUTPUT_LIMIT + 1];
        assert_eq!(
            read_output(&input[..OUTPUT_LIMIT]).await.unwrap(),
            ("x".repeat(OUTPUT_LIMIT), false)
        );
        assert_eq!(
            read_output(input.as_slice()).await.unwrap(),
            ("x".repeat(OUTPUT_LIMIT), true)
        );
    }
}
