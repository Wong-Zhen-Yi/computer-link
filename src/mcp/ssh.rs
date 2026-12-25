//! MCP `run_command` and `cl run`: a command on another computer, over SSH.

use std::collections::VecDeque;
use std::io::IsTerminal;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
#[cfg(unix)]
use std::path::PathBuf;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::json;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::net::TcpStream;
use tokio::process::Command;

use super::Reply;
use crate::lan::{self, Route};
use crate::{settings, tailnet};

const LAN_SSH_PROBE_TIMEOUT: Duration = Duration::from_millis(250);
#[cfg(unix)]
const SSH_MUX_PERSIST_SECS: u64 = 60;
#[cfg(unix)]
const SSH_MUX_START_TIMEOUT: Duration = Duration::from_secs(3);

pub(super) const DEFAULT_TIMEOUT: u64 = 20;
/// Just under the 600 s that Codex waits for a tool (`agents.rs`), so a
/// command that hits the limit still gets its output back.
pub(super) const MAX_TIMEOUT: u64 = 570;
/// How much of the start and the end of each output stream is kept. Errors
/// are usually at the end.
const OUTPUT_HEAD: usize = 8 * 1024;
const OUTPUT_TAIL: usize = 24 * 1024;

/// Never asks for anything: logs in with a key, to a computer already trusted.
const BATCH: &[&str] = &["-oBatchMode=yes", "-oStrictHostKeyChecking=yes"];

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Args {
    pub(super) device: String,
    pub(super) command: String,
    pub(super) user: Option<String>,
    pub(super) port: Option<u16>,
    pub(super) via: Option<String>,
    pub(super) timeout_seconds: Option<u64>,
}

pub(super) async fn run(args: Args) -> Result<Reply> {
    let timeout = args.timeout_seconds.unwrap_or(DEFAULT_TIMEOUT);
    ensure!(
        (1..=MAX_TIMEOUT).contains(&timeout),
        "timeout_seconds must be between 1 and {MAX_TIMEOUT}"
    );
    let via = parse_via(args.via.as_deref())?;
    let mut remote = Remote::prepare(&args.device, args.command, args.user, args.port, via).await?;
    remote.maybe_enable_mux().await;
    let mut ssh = remote.ssh(BATCH);
    #[cfg(windows)]
    ssh.creation_flags(crate::CREATE_NO_WINDOW);

    let mut stdout = Captured::default();
    let mut stderr = Captured::default();
    let limit = Duration::from_secs(timeout);
    let mut status =
        match tokio::time::timeout(limit, capture(&mut ssh, &mut stdout, &mut stderr)).await {
            Ok(status) => Some(status?),
            Err(_) => None,
        };
    // If a multiplexed SSH channel failed to open (e.g. MaxSessions reached or
    // the master exited), fall back once to a direct non-muxed SSH connection.
    if remote.using_mux()
        && status.is_some_and(|s| s.code() == Some(255))
        && stdout.text().is_empty()
    {
        remote.disable_mux();
        let mut direct = remote.ssh(BATCH);
        #[cfg(windows)]
        direct.creation_flags(crate::CREATE_NO_WINDOW);
        stdout = Captured::default();
        stderr = Captured::default();
        status = match tokio::time::timeout(limit, capture(&mut direct, &mut stdout, &mut stderr))
            .await
        {
            Ok(status) => Some(status?),
            Err(_) => None,
        };
    }
    let stderr_text = stderr.text();
    let mut answer = json!({
        "exit_code": status.and_then(|s| s.code()),
        "stdout": stdout.text(),
        "stdout_truncated": stdout.truncated(),
        "stderr_truncated": stderr.truncated(),
    });
    let hint = match status {
        Some(status) => remote.hint(status, &stderr_text),
        None => {
            answer["timed_out"] = true.into();
            Some(format!(
                "SSH timed out after {timeout} s. The remote command may still be running."
            ))
        }
    };
    answer["stderr"] = stderr_text.into();
    if let Some(hint) = hint {
        answer["hint"] = hint.into();
    }
    Ok(Reply {
        text: serde_json::to_string_pretty(&answer)?,
        failed: !status.is_some_and(|s| s.success()),
    })
}

/// `cl run`: runs the command with this terminal's input and output, and
/// returns its exit code.
pub async fn run_in_terminal(
    device: &str,
    command: String,
    user: Option<String>,
    port: Option<u16>,
    via: Route,
) -> Result<i32> {
    let mut remote = Remote::prepare(device, command, user, port, via).await?;
    // Someone at a terminal can answer a password or host key prompt. An agent
    // or a script can't.
    let interactive = std::io::stderr().is_terminal();
    let options: &[&str] = if interactive {
        &["-oStrictHostKeyChecking=ask"]
    } else {
        BATCH
    };
    remote.maybe_enable_mux().await;
    let mut status = remote
        .ssh(options)
        .env("SSH_ASKPASS_REQUIRE", "never")
        .status()
        .await
        .context("could not start the OpenSSH client (ssh)")?;
    if remote.using_mux() && status.code() == Some(255) {
        remote.disable_mux();
        status = remote
            .ssh(options)
            .env("SSH_ASKPASS_REQUIRE", "never")
            .status()
            .await
            .context("could not start the OpenSSH client (ssh)")?;
    }
    if status.code() == Some(255) {
        // Usually ssh's own failure, which it has already explained.
        eprintln!(
            "[cl] ssh exited with 255. If the login was refused, pass --user with your \
             account's name on {0}, or save it in Computer Link's Terminal for {0}.",
            remote.name
        );
    }
    Ok(status.code().unwrap_or(255))
}

fn parse_via(raw: Option<&str>) -> Result<Route> {
    match raw {
        None => Ok(Route::Auto),
        Some(v) => Route::from_arg(v)
            .with_context(|| format!("invalid via `{v}`: use auto, lan or tailscale")),
    }
}

/// A command ready to run on one of the user's computers.
struct Remote {
    name: String,
    ip: IpAddr,
    /// Destination host passed after `--` so OpenSSH matches the device's
    /// `~/.ssh/config` block (`User`, `IdentityFile`, `HostKeyAlias`, `Port`)
    /// regardless of whether a LAN or Tailscale IP is dialled via `-oHostName`.
    ssh_host: String,
    /// Pinned `HostKeyAlias` so OpenSSH verifies the trusted `known_hosts` key
    /// even when dialling a LAN address.
    host_key_alias: Option<String>,
    user: Option<String>,
    port: Option<u16>,
    command: String,
    #[cfg(unix)]
    mux_socket: Option<PathBuf>,
}

/// Effective per-host fields extracted from `ssh -G <host>`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedSshConfig {
    pub(crate) user: Option<String>,
    pub(crate) port: Option<u16>,
    pub(crate) host_key_alias: Option<String>,
    pub(crate) identity_files: Vec<String>,
}

/// Chosen OpenSSH config destination and host-key identity for a device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SshIdentity {
    pub(crate) ssh_host: String,
    pub(crate) host_key_alias: Option<String>,
    pub(crate) configured_port: Option<u16>,
}

pub(crate) fn parse_ssh_config(output: &str) -> ResolvedSshConfig {
    let mut cfg = ResolvedSshConfig::default();
    for line in output.lines() {
        let trimmed = line.trim();
        let Some((key, value)) = trimmed.split_once(' ') else {
            continue;
        };
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        match key {
            "user" => cfg.user = Some(value.to_owned()),
            "port" => cfg.port = value.parse().ok(),
            "hostkeyalias" if !value.eq_ignore_ascii_case("none") => {
                cfg.host_key_alias = Some(value.to_owned());
            }
            "identityfile" => cfg.identity_files.push(value.to_owned()),
            _ => {}
        }
    }
    cfg
}

fn has_custom_ssh_config(cfg: &ResolvedSshConfig, baseline: &ResolvedSshConfig) -> bool {
    cfg.host_key_alias.is_some()
        || (cfg.user.is_some() && cfg.user != baseline.user)
        || (!cfg.identity_files.is_empty() && cfg.identity_files != baseline.identity_files)
        || (cfg.port.is_some() && cfg.port != baseline.port)
}

/// Picks which hostname (`name` or `tailscale_ip`) OpenSSH should match
/// against `~/.ssh/config` so `User`, `IdentityFile`, `Port`, and
/// `HostKeyAlias` are preserved whichever address (`dial_ip`) is dialled.
pub(crate) fn select_ssh_identity(
    name: &str,
    tailscale_ip: Option<IpAddr>,
    candidates: &[(&str, ResolvedSshConfig)],
    baseline: &ResolvedSshConfig,
) -> SshIdentity {
    if let Some((host, cfg)) = candidates
        .iter()
        .find(|(_, cfg)| has_custom_ssh_config(cfg, baseline))
    {
        return SshIdentity {
            ssh_host: (*host).to_owned(),
            host_key_alias: cfg
                .host_key_alias
                .clone()
                .or_else(|| tailscale_ip.map(|ip| ip.to_string())),
            configured_port: cfg.port,
        };
    }
    SshIdentity {
        ssh_host: tailscale_ip
            .map(|ip| ip.to_string())
            .unwrap_or_else(|| name.to_owned()),
        host_key_alias: tailscale_ip.map(|ip| ip.to_string()),
        configured_port: baseline.port,
    }
}

async fn query_ssh_config(host: &str) -> Option<ResolvedSshConfig> {
    let mut cmd = Command::new("ssh");
    cmd.arg("-G")
        .arg("--")
        .arg(host)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(crate::CREATE_NO_WINDOW);
    let out = tokio::time::timeout(Duration::from_secs(2), cmd.output())
        .await
        .ok()?
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(parse_ssh_config(&String::from_utf8_lossy(&out.stdout)))
}

pub(crate) async fn resolve_ssh_identity(name: &str, tailscale_ip: Option<IpAddr>) -> SshIdentity {
    let baseline = query_ssh_config("computer-link-default.invalid")
        .await
        .unwrap_or_default();
    let mut candidates = Vec::new();
    if let Some(cfg) = query_ssh_config(name).await {
        candidates.push((name.to_owned(), cfg));
    }
    let ts_str = tailscale_ip.map(|ip| ip.to_string());
    if let Some(ts) = ts_str.as_deref()
        && ts != name
        && let Some(cfg) = query_ssh_config(ts).await
    {
        candidates.push((ts.to_owned(), cfg));
    }
    let refs: Vec<(&str, ResolvedSshConfig)> = candidates
        .iter()
        .map(|(h, c)| (h.as_str(), c.clone()))
        .collect();
    select_ssh_identity(name, tailscale_ip, &refs, &baseline)
}

impl Remote {
    async fn prepare(
        device: &str,
        command: String,
        user: Option<String>,
        port: Option<u16>,
        via: Route,
    ) -> Result<Self> {
        ensure!(!command.trim().is_empty(), "supply a command to run");
        let port = port.map(super::check_port).transpose()?;
        if let Some(user) = &user {
            check_user(user)?;
        }

        let (name, os, tailscale_ip) = resolve_device_meta(device, via).await?;
        let identity = resolve_ssh_identity(&name, tailscale_ip).await;
        let probe_port = port.or(identity.configured_port).unwrap_or(22);

        let (ip, lan_alias) =
            resolve_ssh_address(&name, device, tailscale_ip, probe_port, via).await?;
        let host_key_alias = identity
            .host_key_alias
            .or_else(|| lan_alias.map(|alias| alias.to_string()));

        let user = match user {
            Some(user) => Some(user),
            None => settings::ssh_user(&name),
        };
        if let Some(user) = &user {
            check_user(user)?;
        }
        let command = if os.eq_ignore_ascii_case("windows")
            && super::launch::windows_command_looks_like_gui(&command)
        {
            super::launch::windows_interactive_command(&command)
        } else {
            command
        };
        Ok(Self {
            name,
            ip,
            ssh_host: identity.ssh_host,
            host_key_alias,
            user,
            port,
            command,
            #[cfg(unix)]
            mux_socket: None,
        })
    }

    #[cfg(not(unix))]
    fn using_mux(&self) -> bool {
        false
    }

    #[cfg(unix)]
    fn using_mux(&self) -> bool {
        self.mux_socket.is_some()
    }

    #[cfg(not(unix))]
    fn disable_mux(&mut self) {}

    #[cfg(unix)]
    fn disable_mux(&mut self) {
        self.mux_socket = None;
    }

    #[cfg(not(unix))]
    async fn maybe_enable_mux(&mut self) {}

    /// Reuses a short-lived background OpenSSH ControlMaster socket on Unix so
    /// bursts of `cl run` calls avoid repeating full TCP+SSH handshakes.
    /// Spawns the master with null stdio so piped `capture()` calls never hang.
    #[cfg(unix)]
    async fn maybe_enable_mux(&mut self) {
        if std::env::var_os("CL_NO_SSH_MUX").is_some() {
            return;
        }
        let Some(sock) = mux_socket_path(self.user.as_deref(), self.ip, self.port) else {
            return;
        };
        if sock.exists() && self.check_mux(&sock).await {
            self.mux_socket = Some(sock);
            return;
        }
        if sock.exists() {
            let _ = std::fs::remove_file(&sock);
        }
        let mut master = Command::new("ssh");
        master
            .args([
                "-MNf",
                "-T",
                "-a",
                "-x",
                "-oConnectTimeout=3",
                "-oClearAllForwardings=yes",
                "-oBatchMode=yes",
                "-oStrictHostKeyChecking=yes",
                "-oControlMaster=yes",
                &format!("-oControlPersist={SSH_MUX_PERSIST_SECS}"),
                "-oPermitLocalCommand=no",
                "-oTunnel=no",
                "-oProxyCommand=none",
                "-oProxyJump=none",
                "-oRemoteCommand=none",
                "-oIgnoreUnknown=WarnWeakCrypto",
                "-oWarnWeakCrypto=no",
            ])
            .arg(format!("-oControlPath={}", sock.display()))
            .arg(format!("-oHostName={}", self.ip));
        if let Some(alias) = &self.host_key_alias {
            master.arg(format!("-oHostKeyAlias={alias}"));
        }
        if let Some(user) = &self.user {
            master.arg("-l").arg(user);
        }
        if let Some(port) = self.port {
            master.arg("-p").arg(port.to_string());
        }
        master
            .arg("--")
            .arg(&self.ssh_host)
            .env("SSH_ASKPASS_REQUIRE", "never")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let started = tokio::time::timeout(SSH_MUX_START_TIMEOUT, master.status()).await;
        if matches!(started, Ok(Ok(s)) if s.success()) && sock.exists() {
            self.mux_socket = Some(sock);
        }
    }

    #[cfg(unix)]
    async fn check_mux(&self, sock: &std::path::Path) -> bool {
        let mut check = Command::new("ssh");
        check
            .args(["-O", "check"])
            .arg(format!("-oControlPath={}", sock.display()))
            .arg("--")
            .arg(&self.ssh_host)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        matches!(
            tokio::time::timeout(Duration::from_secs(1), check.status()).await,
            Ok(Ok(s)) if s.success()
        )
    }

    fn ssh(&self, options: &[&str]) -> Command {
        let mut ssh = Command::new("ssh");
        ssh.args([
            "-T",
            "-a",
            "-x",
            "-oConnectTimeout=5",
            "-oClearAllForwardings=yes",
            "-oForkAfterAuthentication=no",
            "-oPermitLocalCommand=no",
            "-oTunnel=no",
            "-oProxyCommand=none",
            "-oProxyJump=none",
            "-oRemoteCommand=none",
            // The warning about a server without post-quantum key exchange
            // would bury the real error. Older clients lack the option.
            "-oIgnoreUnknown=WarnWeakCrypto",
            "-oWarnWeakCrypto=no",
        ]);
        #[cfg(unix)]
        if let Some(sock) = &self.mux_socket {
            ssh.arg("-oControlMaster=no")
                .arg(format!("-oControlPath={}", sock.display()));
        } else {
            ssh.arg("-oControlPath=none");
        }
        #[cfg(not(unix))]
        ssh.arg("-oControlPath=none");
        ssh.args(options).arg(format!("-oHostName={}", self.ip));
        if let Some(alias) = &self.host_key_alias {
            ssh.arg(format!("-oHostKeyAlias={alias}"));
        }
        if let Some(user) = &self.user {
            ssh.arg("-l").arg(user);
        }
        if let Some(port) = self.port {
            ssh.arg("-p").arg(port.to_string());
        }
        // Pass the device's SSH config host after `--` so OpenSSH resolves
        // User, IdentityFile, and HostKeyAlias from `~/.ssh/config`, while
        // `-oHostName` dials the selected IP.
        ssh.arg("--").arg(&self.ssh_host).arg(&self.command);
        ssh
    }

    /// How to fix a failure of ssh itself.
    fn hint(&self, status: ExitStatus, stderr: &str) -> Option<String> {
        if status.code() != Some(255) {
            return None;
        }
        let name = &self.name;
        if stderr.contains("Host key verification failed") {
            return Some(format!(
                "{name}'s SSH host key is not trusted on this computer. Ask the user to open \
                 {name} in Computer Link's Terminal to check the key and accept it."
            ));
        }
        if stderr.contains("Permission denied (") {
            let login = match &self.user {
                Some(user) => format!("the SSH login for `{user}`"),
                None => "the SSH login".to_owned(),
            };
            return Some(format!(
                "{name} refused {login}. Pass the account's name on {name} as `user`, or ask \
                 the user to save it in Computer Link's Terminal for {name}. The login must \
                 also work without a password prompt, with an SSH key."
            ));
        }
        None
    }
}

/// Resolves a device's canonical short name, OS, and optional Tailscale IP
/// from `tailscale status` or saved LAN pairings.
pub(crate) async fn resolve_device_meta(
    device: &str,
    via: Route,
) -> Result<(String, String, Option<IpAddr>)> {
    match tailnet::status().await {
        Ok(status) => match find(&status, device) {
            Ok((ip, node)) => Ok((node.short_name().to_owned(), node.os.clone(), Some(ip))),
            Err(err) if via == Route::Tailscale => Err(err),
            Err(err) => {
                if let Some(saved) = lan::saved::find_host(device) {
                    Ok((saved.name.clone(), saved.os.clone(), saved.tailscale))
                } else {
                    Err(err)
                }
            }
        },
        Err(err) if via == Route::Tailscale => Err(err),
        Err(err) => {
            if let Some(saved) = lan::saved::find_host(device) {
                Ok((saved.name.clone(), saved.os.clone(), saved.tailscale))
            } else {
                Err(err)
            }
        }
    }
}

/// Windows account names can hold spaces, and domain ones a backslash.
pub(crate) fn check_user(user: &str) -> Result<()> {
    ensure!(
        !user.trim().is_empty()
            && !user.starts_with('-')
            && !user.ends_with('\\')
            && user
                .chars()
                .all(|c| c.is_alphanumeric() || "._@-\\ ".contains(c)),
        "the SSH user name must contain only letters, digits, spaces, periods, underscores, @, \
         hyphens or backslashes"
    );
    Ok(())
}

fn find<'a>(status: &'a tailnet::Status, device: &str) -> Result<(IpAddr, &'a tailnet::Node)> {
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
    Ok((ip, node))
}

/// One output stream: its start and its end.
#[derive(Default)]
struct Captured {
    head: Vec<u8>,
    tail: VecDeque<u8>,
    omitted: usize,
}

impl Captured {
    fn push(&mut self, bytes: &[u8]) {
        let (head, tail) = bytes.split_at(bytes.len().min(OUTPUT_HEAD - self.head.len()));
        self.head.extend_from_slice(head);
        self.tail.extend(tail);
        let excess = self.tail.len().saturating_sub(OUTPUT_TAIL);
        self.tail.drain(..excess);
        self.omitted += excess;
    }

    fn truncated(&self) -> bool {
        self.omitted > 0
    }

    fn text(&self) -> String {
        let mut bytes = self.head.clone();
        if self.truncated() {
            bytes.extend(format!("\n[… {} bytes left out …]\n", self.omitted).bytes());
        }
        bytes.extend(&self.tail);
        String::from_utf8_lossy(&bytes).into_owned()
    }
}

/// Runs `command`. Output read before a timeout drops this stays in
/// `stdout` and `stderr`.
async fn capture(
    command: &mut Command,
    stdout: &mut Captured,
    stderr: &mut Captured,
) -> Result<ExitStatus> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("could not start the OpenSSH client (ssh)")?;
    let out = child.stdout.take().expect("stdout is piped");
    let err = child.stderr.take().expect("stderr is piped");
    let (status, (), ()) = tokio::try_join!(
        child.wait(),
        read_output(out, stdout),
        read_output(err, stderr)
    )
    .context("could not collect SSH command output")?;
    Ok(status)
}

async fn read_output(mut pipe: impl AsyncRead + Unpin, kept: &mut Captured) -> std::io::Result<()> {
    let mut buf = [0; 8192];
    loop {
        let read = pipe.read(&mut buf).await?;
        if read == 0 {
            return Ok(());
        }
        kept.push(&buf[..read]);
    }
}

/// Picks the SSH address for `name`: prefers a reachable saved LAN IP when
/// `via` allows it, pinning `tailscale_ip` as `HostKeyAlias` so OpenSSH checks
/// the same trusted host key.
async fn resolve_ssh_address(
    name: &str,
    device: &str,
    tailscale_ip: Option<IpAddr>,
    port: u16,
    via: Route,
) -> Result<(IpAddr, Option<IpAddr>)> {
    if via != Route::Tailscale {
        let saved = lan::saved::find_host(name).or_else(|| lan::saved::find_host(device));
        if let Some(saved) = saved {
            let local: Vec<(Ipv4Addr, u8)> = lan::addresses()
                .into_iter()
                .map(|(_, ip, prefix)| (ip, prefix))
                .collect();
            let candidates: Vec<Ipv4Addr> = lan::routes(&local, &saved.addresses)
                .into_iter()
                .map(|(_, host_ip)| host_ip)
                .collect();
            if let Some(lan_ip) = probe_first_reachable(&candidates, port).await {
                let alias = tailscale_ip.or(saved.tailscale);
                return Ok((IpAddr::V4(lan_ip), alias));
            }
        }
        if via == Route::Lan {
            bail!("no reachable LAN SSH address for `{name}` on port {port}");
        }
    }
    let ip =
        tailscale_ip.with_context(|| format!("{name} has no usable Tailscale address for SSH"))?;
    Ok((ip, None))
}

async fn probe_first_reachable(ips: &[Ipv4Addr], port: u16) -> Option<Ipv4Addr> {
    for &ip in ips {
        let addr = SocketAddr::new(IpAddr::V4(ip), port);
        if matches!(
            tokio::time::timeout(LAN_SSH_PROBE_TIMEOUT, TcpStream::connect(addr)).await,
            Ok(Ok(_))
        ) {
            return Some(ip);
        }
    }
    None
}

#[cfg(unix)]
fn mux_socket_path(user: Option<&str>, ip: IpAddr, port: Option<u16>) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let dir = settings::data_dir().ok()?.join("ssh-mux");
    if std::fs::create_dir_all(&dir).is_err() {
        return None;
    }
    let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    let key = format!("{}@{}:{}", user.unwrap_or(""), ip, port.unwrap_or(22));
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in key.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x100000001b3);
    }
    Some(dir.join(format!("cl-{hash:016x}")))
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
            find(&status, "PC.tail.ts.net.").unwrap().0.to_string(),
            "100.64.0.2"
        );
        assert_eq!(
            find(&status, "fd7a:115c:a1e0::2").unwrap().0.to_string(),
            "fd7a:115c:a1e0::2"
        );
        for device in ["100.64.0.1", "100.64.0.3", "tagged", "192.168.1.1"] {
            assert!(find(&status, device).is_err(), "{device}");
        }
    }

    #[test]
    fn long_output_keeps_its_start_and_end() {
        let mut kept = Captured::default();
        kept.push(&[b'a'; OUTPUT_HEAD]);
        kept.push(&[b'b'; OUTPUT_TAIL]);
        assert!(!kept.truncated());
        assert_eq!(kept.text().len(), OUTPUT_HEAD + OUTPUT_TAIL);

        kept.push(b"the error");
        assert!(kept.truncated());
        let text = kept.text();
        assert!(text.starts_with("aaa") && text.ends_with("bthe error"));
        assert!(text.contains("[… 9 bytes left out …]"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_timeout_keeps_the_output_so_far() {
        let (mut out, mut err) = (Captured::default(), Captured::default());
        let mut command = Command::new("sh");
        command.args(["-c", "echo begun; echo odd >&2; exec sleep 30"]);
        let timed = tokio::time::timeout(
            Duration::from_secs(2),
            capture(&mut command, &mut out, &mut err),
        );
        assert!(timed.await.is_err());
        assert_eq!((out.text(), err.text()), ("begun\n".into(), "odd\n".into()));
    }

    #[test]
    fn user_names_can_be_windows_accounts() {
        for user in [
            "sam",
            "Wong Remote Box",
            "OFFICE\\sam",
            "sam@example.com",
            "josé",
        ] {
            assert!(check_user(user).is_ok(), "{user}");
        }
        for user in ["", " ", "-oProxyCommand=x", "a;b", "$(x)", "a\\"] {
            assert!(check_user(user).is_err(), "{user}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn refused_logins_say_how_to_fix_them() {
        use std::os::unix::process::ExitStatusExt;
        let remote = Remote {
            name: "pc".into(),
            ip: "100.64.0.2".parse().unwrap(),
            ssh_host: "pc".into(),
            host_key_alias: None,
            user: Some("sam".into()),
            port: None,
            command: "ls".into(),
            mux_socket: None,
        };
        let ended = |code: i32| ExitStatus::from_raw(code << 8);
        let denied = "sam@100.64.0.2: Permission denied (publickey).";
        assert!(remote.hint(ended(255), denied).unwrap().contains("`sam`"));
        let key = "Host key verification failed.";
        assert!(
            remote
                .hint(ended(255), key)
                .unwrap()
                .contains("not trusted")
        );
        // The remote command's own error.
        assert_eq!(remote.hint(ended(1), denied), None);
    }

    #[test]
    fn lan_ssh_pins_tailscale_host_key_alias_and_uses_device_ssh_host() {
        let remote = Remote {
            name: "room-pc".into(),
            ip: "10.77.0.2".parse().unwrap(),
            ssh_host: "room-pc".into(),
            host_key_alias: Some("100.84.147.92".into()),
            user: Some("sam".into()),
            port: None,
            command: "echo hi".into(),
            #[cfg(unix)]
            mux_socket: None,
        };
        let cmd = remote.ssh(BATCH);
        let args: Vec<String> = cmd
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(args.contains(&"-oHostName=10.77.0.2".to_owned()));
        assert!(args.contains(&"-oHostKeyAlias=100.84.147.92".to_owned()));
        assert!(args.contains(&"-oStrictHostKeyChecking=yes".to_owned()));
        let sep = args.iter().position(|a| a == "--").unwrap();
        assert_eq!(args[sep + 1], "room-pc");
        assert_eq!(args[sep + 2], "echo hi");
    }

    #[test]
    fn ssh_config_resolution_preserves_device_user_key_and_host_key_alias_over_lan() {
        let baseline = parse_ssh_config(
            "user wong remote box\nport 22\nidentityfile ~/.ssh/id_rsa\nidentityfile ~/.ssh/id_ed25519\n",
        );
        assert_eq!(baseline.user.as_deref(), Some("wong remote box"));
        assert_eq!(baseline.port, Some(22));
        assert_eq!(baseline.host_key_alias, None);

        let device_cfg = parse_ssh_config(
            "user wong2014\nport 22\nhostkeyalias 100.86.235.83\nidentityfile ~/.ssh/id_ed25519\n",
        );
        let ts: IpAddr = "100.86.235.83".parse().unwrap();

        // Configured under device name -> ssh_host is device name, alias preserved.
        let id = select_ssh_identity(
            "wong2014-ms-7d14",
            Some(ts),
            &[("wong2014-ms-7d14", device_cfg.clone())],
            &baseline,
        );
        assert_eq!(id.ssh_host, "wong2014-ms-7d14");
        assert_eq!(id.host_key_alias.as_deref(), Some("100.86.235.83"));

        // Configured only under Tailscale IP -> ssh_host is Tailscale IP.
        let id_ts = select_ssh_identity(
            "wong2014-ms-7d14",
            Some(ts),
            &[
                ("wong2014-ms-7d14", baseline.clone()),
                ("100.86.235.83", device_cfg),
            ],
            &baseline,
        );
        assert_eq!(id_ts.ssh_host, "100.86.235.83");
        assert_eq!(id_ts.host_key_alias.as_deref(), Some("100.86.235.83"));

        // Neither configured -> falls back to Tailscale IP as ssh_host and alias.
        let id_none = select_ssh_identity(
            "wong2014-ms-7d14",
            Some(ts),
            &[("wong2014-ms-7d14", baseline.clone())],
            &baseline,
        );
        assert_eq!(id_none.ssh_host, "100.86.235.83");
        assert_eq!(id_none.host_key_alias.as_deref(), Some("100.86.235.83"));
    }

    #[cfg(unix)]
    #[test]
    fn disable_mux_falls_back_to_control_path_none() {
        let mut remote = Remote {
            name: "room-pc".into(),
            ip: "10.77.0.2".parse().unwrap(),
            ssh_host: "room-pc".into(),
            host_key_alias: Some("100.84.147.92".into()),
            user: Some("sam".into()),
            port: None,
            command: "echo hi".into(),
            mux_socket: Some(PathBuf::from("/tmp/cl-test-mux")),
        };
        assert!(remote.using_mux());
        let mux_args: Vec<String> = remote
            .ssh(BATCH)
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(mux_args.contains(&"-oControlPath=/tmp/cl-test-mux".to_owned()));

        remote.disable_mux();
        assert!(!remote.using_mux());
        let direct_args: Vec<String> = remote
            .ssh(BATCH)
            .as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        assert!(direct_args.contains(&"-oControlPath=none".to_owned()));
    }
}
