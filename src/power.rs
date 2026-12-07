//! Power requests over Tailscale and Wake-on-LAN broadcasts.

use std::net::{Ipv4Addr, UdpSocket};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};

use crate::proto::{self, Power, Reply, Request};
use crate::{client, lan, phone};

#[derive(clap::Subcommand)]
pub enum Command {
    /// Put a hosting computer to sleep.
    Sleep(Host),
    /// Shut down a hosting computer. Save your work on it first.
    Shutdown(Host),
    /// Restart a hosting computer. Save your work on it first.
    Restart(Host),
    /// Wake a computer using the MAC address of its wired network adapter.
    Wake {
        /// MAC address, such as 00:11:22:33:44:55.
        mac: String,
        /// Online Computer Link host on the target's LAN. Omit to send from this computer.
        #[arg(long, value_name = "DEVICE")]
        via: Option<String>,
        /// Computer Link port on the relay host.
        #[arg(long, requires = "via", default_value_t = proto::DEFAULT_PORT, value_parser = clap::value_parser!(u16).range(1..))]
        port: u16,
    },
}

#[derive(clap::Args)]
pub struct Host {
    /// Tailscale device name or IP.
    device: String,
    /// Computer Link port on the target.
    #[arg(long, default_value_t = proto::DEFAULT_PORT, value_parser = clap::value_parser!(u16).range(1..))]
    port: u16,
}

impl Command {
    pub async fn run(self) -> Result<()> {
        let message = match self {
            Self::Sleep(host) => request(Some(&host.device), host.port, Power::Sleep).await?,
            Self::Shutdown(host) => request(Some(&host.device), host.port, Power::Shutdown).await?,
            Self::Restart(host) => request(Some(&host.device), host.port, Power::Restart).await?,
            Self::Wake { mac, via, port } => {
                let mac = parse_mac(&mac)?;
                request(via.as_deref(), port, Power::Wake { mac }).await?
            }
        };
        println!("{message}");
        Ok(())
    }
}

/// The wake sender can be this computer or an authenticated relay.
pub async fn request(device: Option<&str>, port: u16, action: Power) -> Result<&'static str> {
    if let Some(device) = device {
        let (addr, node) = client::resolve(device, port).await?;
        if let Err(e) = request_remote(addr, action).await {
            // "The request may have taken effect" is misleading for a device
            // that was never reachable.
            if let Some(node) = node.filter(|node| !node.online) {
                bail!(
                    "no answer from {}, and Tailscale reports it as offline; check that it is on, \
                     awake and connected",
                    node.short_name()
                );
            }
            return Err(e);
        }
    } else if let Power::Wake { mac } = action {
        broadcast(mac)?;
    } else {
        bail!("Choose a host for this action");
    }
    Ok(accepted_message(action))
}

pub(crate) async fn request_remote(addr: std::net::SocketAddr, action: Power) -> Result<()> {
    if phone::request_agent(addr, action).await? {
        return Ok(());
    }
    request_host(addr, action).await
}

async fn request_host(addr: std::net::SocketAddr, action: Power) -> Result<()> {
    match crate::peer::call_tailscale(
        addr,
        Request::Power(action),
        Duration::from_secs(40),
        b"power request done",
    )
    .await
    {
        Ok(Some(Reply::PowerAccepted)) => Ok(()),
        Ok(Some(Reply::Refused(reason))) => bail!("{reason}"),
        _ => bail!(
            "No power reply from {addr}. If the host disconnected, the request may have taken \
             effect. Check the computer and make sure its Computer Link version supports power controls."
        ),
    }
}

pub(crate) fn accepted_message(action: Power) -> &'static str {
    match action {
        Power::Sleep => "Sleep requested.",
        Power::Shutdown => "Shutdown requested.",
        Power::Restart => "Restart requested.",
        Power::Wake { .. } => "Wake packet sent. Allow time for the computer to come online.",
    }
}

pub(crate) async fn execute(action: Power) -> Result<()> {
    match action {
        Power::Wake { mac } => broadcast(mac),
        Power::Sleep | Power::Shutdown | Power::Restart => system_action(action).await,
    }
}

#[cfg(any(target_os = "linux", target_os = "macos", windows))]
async fn system_action(action: Power) -> Result<()> {
    #[cfg(target_os = "linux")]
    let (program, args): (std::path::PathBuf, &[&str]) = (
        "systemctl".into(),
        match action {
            Power::Sleep => &["--no-ask-password", "suspend"],
            Power::Shutdown => &["--no-ask-password", "poweroff"],
            Power::Restart => &["--no-ask-password", "reboot"],
            Power::Wake { .. } => unreachable!(),
        },
    );
    #[cfg(target_os = "macos")]
    let (program, args): (std::path::PathBuf, &[&str]) = match action {
        Power::Sleep => ("/usr/bin/pmset".into(), &["sleepnow"]),
        Power::Shutdown => (
            "/usr/bin/osascript".into(),
            &["-e", "tell application \"System Events\" to shut down"],
        ),
        Power::Restart => (
            "/usr/bin/osascript".into(),
            &["-e", "tell application \"System Events\" to restart"],
        ),
        Power::Wake { .. } => unreachable!(),
    };
    #[cfg(windows)]
    let (program, args): (std::path::PathBuf, &[&str]) = match action {
        Power::Sleep => (std::env::current_exe()?, &["windows-suspend"]),
        Power::Shutdown => ("shutdown.exe".into(), &["/s", "/t", "0"]),
        Power::Restart => ("shutdown.exe".into(), &["/r", "/t", "0"]),
        Power::Wake { .. } => unreachable!(),
    };
    let mut command = tokio::process::Command::new(&program);
    command.args(args).kill_on_drop(true);
    #[cfg(windows)]
    command.creation_flags(crate::CREATE_NO_WINDOW);
    let program = program.display();
    let output = tokio::time::timeout(Duration::from_secs(30), command.output())
        .await
        .with_context(|| format!("{program} did not confirm the power request in time"))?
        .with_context(|| format!("could not run {program} on the host"))?;
    ensure!(
        output.status.success(),
        "{program} failed ({}): {}",
        output.status,
        String::from_utf8_lossy(&output.stderr).trim()
    );
    Ok(())
}

/// Runs in a short-lived child so enabling a privilege leaves the host's token alone.
#[cfg(windows)]
pub fn suspend_windows() -> Result<()> {
    use std::io::Error;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::ptr::{null, null_mut};

    use windows_sys::Win32::Foundation::{ERROR_SUCCESS, GetLastError, LUID};
    use windows_sys::Win32::Security::{
        AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_PRIVILEGE_ENABLED,
        SE_SHUTDOWN_NAME, TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES,
    };
    use windows_sys::Win32::System::Power::SetSuspendState;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    // The Win32 calls receive valid buffers and OwnedHandle closes the token handle.
    unsafe {
        let mut token = null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_ADJUST_PRIVILEGES, &mut token) == 0 {
            return Err(Error::last_os_error()).context("could not open the power command's token");
        }
        let token = OwnedHandle::from_raw_handle(token);
        let mut luid = LUID::default();
        if LookupPrivilegeValueW(null(), SE_SHUTDOWN_NAME, &mut luid) == 0 {
            return Err(Error::last_os_error()).context("could not look up SeShutdownPrivilege");
        }
        let privileges = TOKEN_PRIVILEGES {
            PrivilegeCount: 1,
            Privileges: [LUID_AND_ATTRIBUTES {
                Luid: luid,
                Attributes: SE_PRIVILEGE_ENABLED,
            }],
        };
        let adjusted = AdjustTokenPrivileges(
            token.as_raw_handle(),
            0,
            &privileges,
            0,
            null_mut(),
            null_mut(),
        );
        // This call can succeed without assigning a privilege absent from the token.
        if adjusted == 0 || GetLastError() != ERROR_SUCCESS {
            return Err(Error::last_os_error()).context("could not enable SeShutdownPrivilege");
        }
        if !SetSuspendState(false, false, false) {
            return Err(Error::last_os_error()).context("Windows refused to sleep");
        }
    }
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
async fn system_action(_action: Power) -> Result<()> {
    bail!("Sleep, shutdown and restart are supported on Linux, macOS and Windows hosts");
}

/// Reads a MAC address written as `00:11:22:33:44:55`, `00-11-22-33-44-55`,
/// `0011.2233.4455` or `001122334455`, in either case.
pub fn parse_mac(value: &str) -> Result<[u8; 6]> {
    let invalid = || anyhow::anyhow!("Enter a MAC address such as 00:11:22:33:44:55");
    let value = value.trim();
    let separator = value.chars().find(|c| !c.is_ascii_hexdigit());
    let groups: Vec<&str> = match separator {
        None => vec![value],
        Some(c) if matches!(c, ':' | '-' | '.') => value.split(c).collect(),
        Some(_) => return Err(invalid()),
    };
    // Equal groups of two or four digits, or none at all.
    let size = groups[0].len();
    let even = groups.iter().all(|g| g.len() == size);
    if !even || size * groups.len() != 12 || !(groups.len() == 1 || matches!(size, 2 | 4)) {
        return Err(invalid());
    }
    let digits: String = groups.concat();
    if !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(invalid());
    }
    let mut mac = [0; 6];
    for (i, byte) in mac.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&digits[i * 2..i * 2 + 2], 16)?;
    }
    validate_mac(mac)?;
    Ok(mac)
}

fn validate_mac(mac: [u8; 6]) -> Result<()> {
    ensure!(
        mac != [0; 6] && mac[0] & 1 == 0,
        "Use the unicast MAC address of the target's network adapter"
    );
    Ok(())
}

fn magic_packet(mac: [u8; 6]) -> [u8; 102] {
    let mut packet = [0xff; 102];
    packet[6..].as_chunks_mut::<6>().0.fill(mac);
    packet
}

fn broadcast(mac: [u8; 6]) -> Result<()> {
    validate_mac(mac)?;
    let packet = magic_packet(mac);
    let mut sent = false;
    let mut last_error = None;
    for (_, ip, prefix) in lan::addresses()
        .into_iter()
        .filter(|a| (1..31).contains(&a.2))
    {
        let destination = Ipv4Addr::from(u32::from(ip) | (u32::MAX >> prefix));
        let result = (|| -> std::io::Result<()> {
            let socket = UdpSocket::bind((ip, 0))?;
            socket.set_broadcast(true)?;
            socket.send_to(&packet, (destination, 9))?;
            Ok(())
        })();
        match result {
            Ok(()) => sent = true,
            Err(e) => last_error = Some(e),
        }
    }
    if sent {
        return Ok(());
    }
    if let Some(e) = last_error {
        return Err(e).context("could not broadcast the wake packet");
    }
    bail!("The wake sender has no private or link-local IPv4 broadcast network");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wake_packet_contains_sync_bytes_and_sixteen_copies_of_the_mac() {
        let mac = parse_mac("02-11-aa-BB-44-55").unwrap();
        assert_eq!(mac, [2, 17, 170, 187, 68, 85]);
        let packet = magic_packet(mac);
        assert_eq!(&packet[..6], &[255; 6]);
        assert_eq!(&packet[6..], mac.repeat(16));
        for valid in ["02:11:aa:bb:44:55", "0211AABB4455", "0211.aabb.4455"] {
            assert_eq!(parse_mac(valid).unwrap(), mac, "{valid}");
        }
        for invalid in [
            "0211aabb445",
            "02:11:aa:bb:4455",
            "0211.aabb4455",
            "02 11 aa bb 44 55",
            "00:00:00:00:00:00",
            "01:11:aa:bb:44:55",
            "02:11-aa:bb:44:55",
            "02:11:α:bb:44:55",
            "02:11:aa:bb:44:5",
        ] {
            assert!(parse_mac(invalid).is_err(), "{invalid}");
        }
    }
}
