//! Native messaging companion for the unpacked Chrome extension.

use std::fs;
use std::io::{self, Read, Write};
use std::net::Ipv4Addr;
use std::num::NonZeroU16;
#[cfg(target_os = "linux")]
use std::os::unix::fs::PermissionsExt;
#[cfg(target_os = "linux")]
use std::os::unix::process::CommandExt;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
use std::path::Path;
#[cfg(target_os = "linux")]
use std::path::PathBuf;
use std::process::{Command, Stdio};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::{host_runtime, settings, tailnet};

const HOST: &str = "com.open_remote_desktop.ord";
const ORIGIN: &str = "chrome-extension://ooiblfeheelfoijkiplpameboibogcko/";
const MAX_REQUEST: u32 = 4096;
const MAX_REPLY: usize = 1024 * 1024;

#[derive(clap::Subcommand)]
pub enum InstallAction {
    /// Register the companion with Chrome.
    Install,
    /// Remove the companion registration from Chrome.
    Uninstall,
}

#[cfg(target_os = "linux")]
pub fn setup(user_data_dir: Option<PathBuf>, action: InstallAction) -> Result<()> {
    let root = match user_data_dir {
        Some(dir) => std::path::absolute(dir)?,
        None => chrome_data_dir()?,
    };
    let folder = root.join("NativeMessagingHosts");
    let manifest = folder.join(format!("{HOST}.json"));
    let wrapper = folder.join(format!("{HOST}.sh"));
    match action {
        InstallAction::Install => {
            let exe = std::env::current_exe()?;
            let exe = exe.to_str().context("ORD path must be valid UTF-8")?;
            let quoted_exe = exe.replace('\'', "'\"'\"'");
            settings::atomic_write(&wrapper, |file| {
                writeln!(file, "#!/bin/sh\nexec '{quoted_exe}' chrome-native \"$1\"")?;
                file.set_permissions(fs::Permissions::from_mode(0o700))?;
                Ok(())
            })?;
            write_manifest(&manifest, &wrapper)?;
            println!("ORD companion registered at {}", manifest.display());
        }
        InstallAction::Uninstall => {
            for path in [&manifest, &wrapper] {
                remove_file(path)?;
            }
            println!("ORD companion removed from {}", root.display());
        }
    }
    Ok(())
}

#[cfg(windows)]
pub fn setup(action: InstallAction) -> Result<()> {
    use windows_registry::CURRENT_USER;

    let key = format!(r"Software\Google\Chrome\NativeMessagingHosts\{HOST}");
    let manifest = settings::data_dir()?
        .join("chrome")
        .join(format!("{HOST}.json"));
    match action {
        InstallAction::Install => {
            let path = manifest
                .to_str()
                .context("Chrome manifest path must be valid UTF-8")?;
            write_manifest(&manifest, &std::env::current_exe()?)?;
            CURRENT_USER
                .create(&key)
                .and_then(|registry| registry.set_string("", path))
                .context("could not register ORD with Chrome for this Windows account")?;
            println!("ORD companion registered with Chrome.");
        }
        InstallAction::Uninstall => {
            match CURRENT_USER.remove_tree(&key) {
                // HRESULT_FROM_WIN32(ERROR_FILE_NOT_FOUND)
                Err(e) if e.code().0 as u32 == 0x80070002 => {}
                result => result.context("could not remove ORD's Chrome registration")?,
            }
            remove_file(&manifest)?;
            println!("ORD companion removed from Chrome.");
        }
    }
    Ok(())
}

fn write_manifest(manifest: &Path, executable: &Path) -> Result<()> {
    let executable = executable
        .to_str()
        .context("Chrome companion path must be valid UTF-8")?;
    settings::atomic_write(manifest, |file| {
        serde_json::to_writer_pretty(
            file,
            &serde_json::json!({
                "name": HOST,
                "description": "Open Remote Desktop companion",
                "path": executable,
                "type": "stdio",
                "allowed_origins": [ORIGIN],
            }),
        )?;
        Ok(())
    })
}

fn remove_file(path: &Path) -> Result<()> {
    match fs::remove_file(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        result => result.with_context(|| format!("could not remove {}", path.display())),
    }
}

#[cfg(target_os = "linux")]
fn chrome_data_dir() -> Result<PathBuf> {
    if let Some(dir) = absolute_env("CHROME_USER_DATA_DIR") {
        return Ok(dir);
    }
    let config = absolute_env("CHROME_CONFIG_HOME")
        .or_else(|| absolute_env("XDG_CONFIG_HOME"))
        .or_else(|| std::env::home_dir().map(|home| home.join(".config")))
        .context("could not find Chrome's configuration directory")?;
    Ok(config.join("google-chrome"))
}

#[cfg(target_os = "linux")]
fn absolute_env(key: &str) -> Option<PathBuf> {
    std::env::var_os(key)
        .map(PathBuf::from)
        .filter(|dir| dir.is_absolute())
}

#[derive(Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
enum Request {
    Devices {},
    OpenApp {},
    Connect {
        address: Ipv4Addr,
        port: NonZeroU16,
        view_only: bool,
    },
    Browse {
        address: Ipv4Addr,
        port: NonZeroU16,
    },
}

#[derive(Serialize)]
#[serde(tag = "result", rename_all = "snake_case")]
enum Reply {
    Devices { devices: Vec<Device> },
    Launched,
    Error { message: String },
}

#[derive(Serialize)]
struct Device {
    name: String,
    address: Ipv4Addr,
    online: bool,
}

pub fn run(origin: &str) -> Result<()> {
    ensure!(origin == ORIGIN, "unrecognized Chrome extension origin");
    let reply = match read_request(io::stdin().lock()).and_then(handle) {
        Ok(reply) => reply,
        Err(e) => Reply::Error {
            message: format!("{e:#}"),
        },
    };
    let mut body = serde_json::to_vec(&reply)?;
    if body.len() > MAX_REPLY {
        body = serde_json::to_vec(&Reply::Error {
            message: "ORD's reply is too large for Chrome.".into(),
        })?;
    }
    let mut stdout = io::stdout().lock();
    stdout.write_all(&(body.len() as u32).to_ne_bytes())?;
    stdout.write_all(&body)?;
    stdout.flush()?;
    Ok(())
}

fn read_request(mut input: impl Read) -> Result<Request> {
    let mut header = [0; 4];
    input.read_exact(&mut header)?;
    let size = u32::from_ne_bytes(header);
    ensure!(size <= MAX_REQUEST, "Chrome request is too large");
    let mut body = vec![0; size as usize];
    input.read_exact(&mut body)?;
    serde_json::from_slice(&body).context("invalid Chrome request")
}

fn handle(request: Request) -> Result<Reply> {
    match request {
        Request::Devices {} => Ok(Reply::Devices {
            devices: devices()?,
        }),
        Request::OpenApp {} => launch(&["gui".into()]),
        Request::Connect {
            address,
            port,
            view_only,
        } => launch_session(address, port, view_only.then_some("--view-only")),
        Request::Browse { address, port } => launch_session(address, port, Some("--video")),
    }
}

fn devices() -> Result<Vec<Device>> {
    let status = host_runtime()?.block_on(tailnet::status())?;
    ensure!(
        status.self_node.user_id != 0,
        "could not identify your Tailscale account"
    );
    let mut devices: Vec<_> = status
        .owned_peers()
        .filter_map(|node| {
            let std::net::IpAddr::V4(address) = node.ipv4()? else {
                return None;
            };
            tailnet::is_tailnet_ip(address.into()).then(|| Device {
                name: node.short_name().to_string(),
                address,
                online: node.online,
            })
        })
        .collect();
    devices.sort_by(|a, b| {
        b.online
            .cmp(&a.online)
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.address.cmp(&b.address))
    });
    Ok(devices)
}

fn launch_session(address: Ipv4Addr, port: NonZeroU16, option: Option<&str>) -> Result<Reply> {
    ensure!(
        tailnet::is_tailnet_ip(address.into())
            && devices()?
                .iter()
                .any(|device| device.address == address && device.online),
        "that device is unavailable on your tailnet"
    );
    let mut args = vec![
        "chrome-launch".into(),
        address.to_string(),
        port.to_string(),
    ];
    args.extend(option.map(str::to_string));
    launch(&args)
}

fn launch(args: &[String]) -> Result<Reply> {
    let mut command = Command::new(std::env::current_exe()?);
    #[cfg(target_os = "linux")]
    command.process_group(0);
    #[cfg(windows)]
    command.creation_flags(crate::CREATE_NO_WINDOW);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .context("could not start the ORD desktop app")?;
    Ok(Reply::Launched)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_actions_reject_extra_fields() {
        assert!(serde_json::from_str::<Request>(r#"{"action":"open_app"}"#).is_ok());
        assert!(serde_json::from_str::<Request>(r#"{"action":"devices"}"#).is_ok());
        assert!(
            serde_json::from_str::<Request>(r#"{"action":"open_app","args":["host"]}"#).is_err()
        );
        assert!(serde_json::from_str::<Request>(r#"{"action":"devices","port":1}"#).is_err());
    }
}
