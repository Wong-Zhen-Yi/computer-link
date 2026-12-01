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
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::{host_runtime, settings, tailnet};

const HOST: &str = "com.computer_link.companion";
/// The companion's name before the rename to Computer Link. Its
/// registration is removed when found.
const LEGACY_HOST: &str = "com.open_remote_desktop.ord";
const ORIGIN: &str = "chrome-extension://ooiblfeheelfoijkiplpameboibogcko/";
const MAX_REQUEST: u32 = 4096;
const MAX_REPLY: usize = 1024 * 1024;

/// Where Chrome looks for the Computer Link companion on this computer.
pub struct Registration {
    #[cfg(target_os = "linux")]
    root: PathBuf,
}

#[cfg(target_os = "linux")]
impl Registration {
    /// `user_data_dir` is Chrome's user data directory, when it isn't the default.
    pub fn new(user_data_dir: Option<PathBuf>) -> Result<Self> {
        let root = match user_data_dir {
            Some(dir) => std::path::absolute(dir)?,
            None => chrome_data_dir()?,
        };
        Ok(Self { root })
    }

    /// Chrome creates its user data directory the first time it runs.
    pub fn chrome_found(&self) -> bool {
        self.root.is_dir()
    }

    fn manifest(&self) -> PathBuf {
        self.file(HOST, "json")
    }

    fn wrapper(&self) -> PathBuf {
        self.file(HOST, "sh")
    }

    fn file(&self, host: &str, extension: &str) -> PathBuf {
        self.root
            .join("NativeMessagingHosts")
            .join(format!("{host}.{extension}"))
    }

    /// The manifest and wrapper from before the rename to Computer Link.
    fn legacy_files(&self) -> [PathBuf; 2] {
        [self.file(LEGACY_HOST, "json"), self.file(LEGACY_HOST, "sh")]
    }

    fn script(exe: &Path) -> Result<String> {
        let exe = exe
            .to_str()
            .context("Computer Link's path must be valid UTF-8")?;
        let quoted_exe = exe.replace('\'', "'\"'\"'");
        Ok(format!(
            "#!/bin/sh\nexec '{quoted_exe}' chrome-native \"$1\"\n"
        ))
    }

    /// Whether Chrome would start `exe` as the companion, and nothing is left
    /// from before the rename.
    pub fn points_to(&self, exe: &Path) -> bool {
        manifest_path(&self.manifest()).is_some_and(|path| path == self.wrapper())
            && Self::script(exe)
                .is_ok_and(|script| fs::read_to_string(self.wrapper()).is_ok_and(|s| s == script))
            && !self.legacy_files().iter().any(|file| file.exists())
    }

    pub fn install(&self, exe: &Path) -> Result<()> {
        let script = Self::script(exe)?;
        settings::atomic_write(&self.wrapper(), |file| {
            file.write_all(script.as_bytes())?;
            file.set_permissions(fs::Permissions::from_mode(0o700))?;
            Ok(())
        })?;
        write_manifest(&self.manifest(), &self.wrapper())?;
        self.legacy_files()
            .iter()
            .try_for_each(|file| remove_file(file))
    }

    pub fn uninstall(&self) -> Result<()> {
        remove_file(&self.manifest())?;
        remove_file(&self.wrapper())?;
        self.legacy_files()
            .iter()
            .try_for_each(|file| remove_file(file))
    }

    pub fn location(&self) -> String {
        self.manifest().display().to_string()
    }
}

#[cfg(windows)]
impl Registration {
    const KEY: &str = r"Software\Google\Chrome\NativeMessagingHosts\com.computer_link.companion";
    const LEGACY_KEY: &str =
        r"Software\Google\Chrome\NativeMessagingHosts\com.open_remote_desktop.ord";

    pub fn new() -> Result<Self> {
        Ok(Self {})
    }

    pub fn chrome_found(&self) -> bool {
        std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .is_some_and(|dir| dir.join(r"Google\Chrome\User Data").is_dir())
    }

    fn manifest(&self) -> Result<PathBuf> {
        Ok(settings::data_dir()?
            .join("chrome")
            .join(format!("{HOST}.json")))
    }

    /// Whether Chrome would start `exe` as the companion, and nothing is left
    /// from before the rename.
    pub fn points_to(&self, exe: &Path) -> bool {
        let Ok(manifest) = self.manifest() else {
            return false;
        };
        windows_registry::CURRENT_USER
            .open(Self::KEY)
            .and_then(|key| key.get_string(""))
            .is_ok_and(|registered| Path::new(&registered) == manifest)
            && manifest_path(&manifest).is_some_and(|path| path == exe)
            && windows_registry::CURRENT_USER
                .open(Self::LEGACY_KEY)
                .is_err()
    }

    /// Removes the registration from before the rename to Computer Link.
    fn remove_legacy(&self) -> Result<()> {
        Self::remove_key(Self::LEGACY_KEY)?;
        remove_file(
            &settings::data_dir()?
                .join("chrome")
                .join(format!("{LEGACY_HOST}.json")),
        )
    }

    fn remove_key(key: &str) -> Result<()> {
        match windows_registry::CURRENT_USER.remove_tree(key) {
            // HRESULT_FROM_WIN32(ERROR_FILE_NOT_FOUND)
            Err(e) if e.code().0 as u32 == 0x80070002 => Ok(()),
            result => result.context("could not remove Computer Link's Chrome registration"),
        }
    }

    pub fn install(&self, exe: &Path) -> Result<()> {
        let manifest = self.manifest()?;
        let path = manifest
            .to_str()
            .context("Chrome manifest path must be valid UTF-8")?;
        write_manifest(&manifest, exe)?;
        windows_registry::CURRENT_USER
            .create(Self::KEY)
            .and_then(|registry| registry.set_string("", path))
            .context("could not register Computer Link with Chrome for this Windows account")?;
        self.remove_legacy()
    }

    pub fn uninstall(&self) -> Result<()> {
        Self::remove_key(Self::KEY)?;
        remove_file(&self.manifest()?)?;
        self.remove_legacy()
    }

    pub fn location(&self) -> String {
        "Chrome for this Windows account".into()
    }
}

/// The program a companion manifest starts, if the manifest is readable.
fn manifest_path(manifest: &Path) -> Option<PathBuf> {
    let manifest: serde_json::Value = serde_json::from_slice(&fs::read(manifest).ok()?).ok()?;
    manifest["path"].as_str().map(PathBuf::from)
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
                "description": "Computer Link companion",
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
            message: "Computer Link's reply is too large for Chrome.".into(),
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
    }
}

fn devices() -> Result<Vec<Device>> {
    let status = host_runtime()?.block_on(tailnet::status())?;
    ensure!(
        status.self_node.user_id != 0,
        "could not identify your Tailscale account"
    );
    let mut devices: Vec<_> = status
        .hosts()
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
        .context("could not start the Computer Link desktop app")?;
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
