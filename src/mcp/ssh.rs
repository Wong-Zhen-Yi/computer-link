//! MCP `run_command` and `cl run`: a command on another computer, over SSH.

use std::collections::VecDeque;
use std::io::IsTerminal;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::json;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::process::Command;

use super::Reply;
use super::powershell::{self, Invocation};
use crate::lan::{self, Route};
use crate::{settings, tailnet};

const LAN_SSH_PROBE_TIMEOUT: Duration = Duration::from_millis(250);
#[cfg(unix)]
const SSH_MUX_PERSIST_SECS: u64 = 60;
#[cfg(unix)]
const SSH_MUX_START_TIMEOUT: Duration = Duration::from_secs(3);

/// Long enough for a check or a small script. At 20 s, agents lost commands
/// that were about to finish and started them a second time.
pub(super) const DEFAULT_TIMEOUT: u64 = 120;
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
    pub(super) command: Option<String>,
    /// A script on this computer to run there instead of `command`.
    pub(super) script_file: Option<String>,
    pub(super) user: Option<String>,
    pub(super) port: Option<u16>,
    pub(super) via: Option<String>,
    pub(super) cwd: Option<String>,
    pub(super) shell: Option<String>,
    pub(super) timeout_seconds: Option<u64>,
}

pub(super) async fn run(args: Args) -> Result<Reply> {
    let timeout = args.timeout_seconds.unwrap_or(DEFAULT_TIMEOUT);
    ensure!(
        (1..=MAX_TIMEOUT).contains(&timeout),
        "timeout_seconds must be between 1 and {MAX_TIMEOUT}"
    );
    let via = parse_via(args.via.as_deref())?;
    let (command, shell) = command_or_script(
        args.command,
        args.script_file.as_deref().map(Path::new),
        args.shell,
    )?;
    let mut remote = Remote::prepare_with_options(
        &args.device,
        command,
        args.user,
        args.port,
        via,
        args.cwd.as_deref(),
        shell.as_deref(),
    )
    .await?;
    remote.maybe_enable_mux().await;
    let mut ssh = remote.ssh(BATCH);
    #[cfg(windows)]
    ssh.creation_flags(crate::CREATE_NO_WINDOW);

    let mut stdout = Captured::default();
    let mut stderr = Captured::default();
    let limit = Duration::from_secs(timeout);
    let mut status = match tokio::time::timeout(
        limit,
        capture(&mut ssh, remote.stdin(), &mut stdout, &mut stderr),
    )
    .await
    {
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
        status = match tokio::time::timeout(
            limit,
            capture(&mut direct, remote.stdin(), &mut stdout, &mut stderr),
        )
        .await
        {
            Ok(status) => Some(status?),
            Err(_) => None,
        };
    }
    let stdout_text = stdout.text();
    let stderr_text = powershell::plain_errors(&stderr.text());
    let ps_outcome = if remote.powershell {
        powershell_outcome(
            status.and_then(|s| s.code()),
            &stdout_text,
            &stderr_text,
            stderr.truncated(),
        )
    } else {
        None
    };
    let mut answer = json!({
        "exit_code": status.and_then(|s| s.code()),
        "stdout": stdout_text,
        "stdout_truncated": stdout.truncated(),
        "stderr_truncated": stderr.truncated(),
    });
    let (failed, hint) = match (status, ps_outcome) {
        (Some(_), Some(outcome)) => (outcome.failed, outcome.hint.map(str::to_owned)),
        (Some(status), None) => (!status.success(), remote.hint(status, &stderr_text)),
        (None, _) => {
            answer["timed_out"] = true.into();
            (
                true,
                Some(format!(
                    "SSH timed out after {timeout} s. The remote command may still be running: check on it \
                     before starting it again. Use a longer timeout_seconds (up to {MAX_TIMEOUT}), or \
                     Render Link for long compute/render work."
                )),
            )
        }
    };
    answer["stderr"] = stderr_text.into();
    if let Some(hint) = hint {
        answer["hint"] = hint.into();
    }
    Reply::json(&answer, failed)
}

#[derive(Debug, PartialEq, Eq)]
struct PowerShellOutcome {
    failed: bool,
    hint: Option<&'static str>,
}

/// Interprets a PowerShell exit code 1 with an empty, untruncated error stream.
/// When stdout has output, this commonly comes from a silenced cmdlet miss at
/// the end of a query; when stdout is also empty, treat it as a failure so
/// genuine silent failures (`exit 1`, failing native tools) are not hidden.
fn powershell_outcome(
    exit_code: Option<i32>,
    stdout: &str,
    stderr: &str,
    stderr_truncated: bool,
) -> Option<PowerShellOutcome> {
    if exit_code != Some(1) || !stderr.trim().is_empty() || stderr_truncated {
        return None;
    }
    if stdout.trim().is_empty() {
        Some(PowerShellOutcome {
            failed: true,
            hint: Some(
                "PowerShell exited with 1 and wrote no output. Either the command failed \
                 silently, or its last command found nothing with errors silenced.",
            ),
        })
    } else {
        Some(PowerShellOutcome {
            failed: false,
            hint: Some(
                "PowerShell ends with 1 when its last command found nothing or reported failure, \
                 even if that was silenced. It wrote no error, so judge by stdout.",
            ),
        })
    }
}

/// The options of `cl run`.
pub struct RunOptions {
    pub user: Option<String>,
    pub port: Option<u16>,
    pub via: Route,
    pub cwd: Option<String>,
    pub shell: Option<String>,
    pub script_file: Option<PathBuf>,
}

/// `cl run`: runs the command with this terminal's input and output, and
/// returns its exit code.
pub async fn run_in_terminal(device: &str, command: String, options: RunOptions) -> Result<i32> {
    let RunOptions {
        user,
        port,
        via,
        cwd,
        shell,
        script_file,
    } = options;
    let command = Some(command).filter(|c| !c.trim().is_empty());
    let (command, shell) = command_or_script(command, script_file.as_deref(), shell)?;
    let mut remote = Remote::prepare_with_options(
        device,
        command,
        user,
        port,
        via,
        cwd.as_deref(),
        shell.as_deref(),
    )
    .await?;
    // Someone at a terminal can answer a password or host key prompt. An agent
    // or a script can't.
    let interactive = std::io::stderr().is_terminal();
    let options: &[&str] = if interactive {
        &["-oStrictHostKeyChecking=ask"]
    } else {
        BATCH
    };
    remote.maybe_enable_mux().await;
    let mut ssh_cmd = remote.ssh(options);
    ssh_cmd.env("SSH_ASKPASS_REQUIRE", "never");
    #[cfg(windows)]
    if !interactive {
        ssh_cmd.creation_flags(crate::CREATE_NO_WINDOW);
    }
    let mut status = remote.show(ssh_cmd, interactive).await?;
    if remote.using_mux() && status.code() == Some(255) {
        remote.disable_mux();
        let mut direct_cmd = remote.ssh(options);
        direct_cmd.env("SSH_ASKPASS_REQUIRE", "never");
        #[cfg(windows)]
        if !interactive {
            direct_cmd.creation_flags(crate::CREATE_NO_WINDOW);
        }
        status = remote.show(direct_cmd, interactive).await?;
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

/// The command to run and its shell. A script file brings its own shell when it
/// has a known extension.
fn command_or_script(
    command: Option<String>,
    script_file: Option<&Path>,
    shell: Option<String>,
) -> Result<(String, Option<String>)> {
    let Some(path) = script_file else {
        return Ok((command.context("supply a command to run")?, shell));
    };
    ensure!(
        command.is_none(),
        "supply either a command or a script file, not both"
    );
    let script = std::fs::read_to_string(path)
        .with_context(|| format!("could not read {} on this computer", path.display()))?;
    let shell = shell.or_else(|| {
        let extension = path.extension()?.to_str()?.to_ascii_lowercase();
        let shell = match extension.as_str() {
            "ps1" => "powershell",
            "sh" => "sh",
            "bash" => "bash",
            _ => return None,
        };
        Some(shell.to_owned())
    });
    ensure!(
        shell.is_some(),
        "supply `shell` for {}: its extension is not .ps1, .sh or .bash",
        path.display()
    );
    Ok((script.trim_start_matches('\u{feff}').to_owned(), shell))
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
    /// Host whose OpenSSH config applies even when the chosen route is a LAN IP.
    ssh_host: String,
    host_key_alias: Option<String>,
    #[cfg(unix)]
    mux_config: Option<ResolvedSshConfig>,
    user: Option<String>,
    port: Option<u16>,
    command: String,
    /// Sent to the command's standard input: a script too long for its line.
    stdin: Option<Vec<u8>>,
    /// Whether Computer Link starts PowerShell on the other side itself.
    powershell: bool,
    #[cfg(unix)]
    mux_socket: Option<PathBuf>,
}

/// Effective per-host fields extracted from `ssh -G <host>`.
#[derive(Debug, Default, Clone, PartialEq, Eq, Hash)]
struct ResolvedSshConfig {
    user: Option<String>,
    port: Option<u16>,
    host_key_alias: Option<String>,
    identity_files: Vec<String>,
}

/// Chosen OpenSSH config destination and host-key identity for a device.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SshIdentity {
    pub(super) ssh_host: String,
    pub(super) host_key_alias: Option<String>,
    pub(super) configured_port: Option<u16>,
}

fn parse_ssh_config(output: &str) -> ResolvedSshConfig {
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
            "port" => cfg.port = value.parse().ok().filter(|p| *p != 0),
            "hostkeyalias" if !value.eq_ignore_ascii_case("none") => {
                cfg.host_key_alias = Some(value.to_owned());
            }
            "identityfile" => cfg.identity_files.push(value.to_owned()),
            _ => {}
        }
    }
    cfg
}

/// Only pass bare host names to OpenSSH, which otherwise also interprets
/// user@host and URI forms as destinations.
fn config_host(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}

const DEFAULT_CONFIG_HOST: &str = "computer-link-default.invalid";

/// Prefer a host-specific name entry. Otherwise keep the original IP-based
/// config, including when the client does not support ssh -G.
fn select_ssh_identity(
    name: &str,
    tailscale_ip: Option<IpAddr>,
    port: Option<u16>,
    baseline: Option<ResolvedSshConfig>,
    named: Option<ResolvedSshConfig>,
    addressed: Option<ResolvedSshConfig>,
) -> (SshIdentity, Option<ResolvedSshConfig>) {
    let (ssh_host, config) = if config_host(name)
        && (tailscale_ip.is_none() || (baseline.is_some() && named.is_some() && named != baseline))
    {
        (name.to_owned(), named)
    } else if let Some(ip) = tailscale_ip {
        (ip.to_string(), addressed)
    } else {
        (DEFAULT_CONFIG_HOST.to_owned(), baseline)
    };
    let configured_port = config.as_ref().and_then(|cfg| cfg.port);
    let host_key_alias = config
        .as_ref()
        .and_then(|cfg| cfg.host_key_alias.clone())
        .or_else(|| {
            // Match the entry OpenSSH saved on the Tailscale route, including
            // the bracketed address for a nonstandard port.
            let ip = tailscale_ip?;
            Some(match port.or(configured_port).unwrap_or(22) {
                22 => ip.to_string(),
                p => format!("[{ip}]:{p}"),
            })
        });
    (
        SshIdentity {
            ssh_host,
            host_key_alias,
            configured_port,
        },
        config,
    )
}

async fn query_ssh_config(host: Option<&str>) -> Option<ResolvedSshConfig> {
    let host = host?;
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

async fn resolve_ssh_config(
    name: &str,
    tailscale_ip: Option<IpAddr>,
    port: Option<u16>,
) -> (SshIdentity, Option<ResolvedSshConfig>) {
    let address = tailscale_ip.map(|ip| ip.to_string());
    let named = config_host(name) && address.as_deref() != Some(name);
    let (baseline, by_name, by_ip) = tokio::join!(
        query_ssh_config(Some(DEFAULT_CONFIG_HOST)),
        query_ssh_config(named.then_some(name)),
        query_ssh_config(address.as_deref()),
    );
    select_ssh_identity(name, tailscale_ip, port, baseline, by_name, by_ip)
}

pub(super) async fn resolve_ssh_identity(
    name: &str,
    tailscale_ip: Option<IpAddr>,
    port: Option<u16>,
) -> SshIdentity {
    resolve_ssh_config(name, tailscale_ip, port).await.0
}

/// An explicit Tailscale request never falls back to a saved LAN pairing.
pub(super) async fn resolve_device_meta(
    device: &str,
    via: Route,
) -> Result<(String, String, Option<IpAddr>)> {
    let result = tailnet::status().await.and_then(|status| {
        let (ip, node) = find(&status, device)?;
        Ok((node.short_name().to_owned(), node.os.clone(), Some(ip)))
    });
    if result.is_err()
        && via != Route::Tailscale
        && let Some(saved) = lan::saved::find_host(device)
    {
        return Ok((saved.name, saved.os, saved.tailscale));
    }
    result
}

impl Remote {
    async fn prepare_with_options(
        device: &str,
        command: String,
        user: Option<String>,
        port: Option<u16>,
        via: Route,
        cwd: Option<&str>,
        shell: Option<&str>,
    ) -> Result<Self> {
        ensure!(!command.trim().is_empty(), "supply a command to run");
        let port = port.map(super::check_port).transpose()?;
        if let Some(user) = &user {
            check_user(user)?;
        }

        let (name, os, tailscale_ip) = resolve_device_meta(device, via).await?;
        let (identity, _config) = resolve_ssh_config(&name, tailscale_ip, port).await;
        let port = port.or(identity.configured_port);
        let (ip, lan_alias) =
            resolve_ssh_address(&name, device, tailscale_ip, port.unwrap_or(22), via).await?;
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
        // Delegated SSH commands (`cl run` and MCP `run_command`) always run
        // headlessly inside the SSH session and never escalate into a visible
        // interactive desktop window. Callers that explicitly want a GUI app
        // on the remote desktop use `launch_app`.
        let Invocation { command, stdin } = wrap_remote_command(&os, &command, cwd, shell)?;
        let powershell = command.contains(" -NoProfile -NonInteractive -EncodedCommand ");
        Ok(Self {
            name,
            ip,
            ssh_host: identity.ssh_host,
            host_key_alias,
            #[cfg(unix)]
            mux_config: _config,
            user,
            port,
            command,
            stdin,
            powershell,
            #[cfg(unix)]
            mux_socket: None,
        })
    }

    fn stdin(&self) -> Option<&[u8]> {
        self.stdin.as_deref()
    }

    /// Runs `ssh` with this terminal's output, and its input unless a script
    /// needs that. PowerShell's error stream is turned back into text.
    async fn show(&self, mut ssh: Command, interactive: bool) -> Result<ExitStatus> {
        // A password or host key prompt has to reach the person at once.
        let clean = self.powershell && !interactive;
        if self.stdin.is_some() {
            ssh.stdin(Stdio::piped());
        }
        if clean {
            ssh.stderr(Stdio::piped());
        }
        let mut child = ssh
            .spawn()
            .context("could not start the OpenSSH client (ssh)")?;
        let input = child.stdin.take();
        let errors = child.stderr.take();
        let show_errors = async {
            let Some(errors) = errors else { return Ok(()) };
            let mut lines = BufReader::new(errors);
            let mut line = Vec::new();
            let mut in_clixml = false;
            while lines.read_until(b'\n', &mut line).await? > 0 {
                let text = String::from_utf8_lossy(&line);
                let text = text.trim_end_matches(['\r', '\n']);
                if let Some(out) = clean_stderr_line(text, &mut in_clixml) {
                    eprint!("{out}");
                }
                line.clear();
            }
            Ok(())
        };
        let (status, (), ()) =
            tokio::try_join!(child.wait(), feed(input, self.stdin()), show_errors)
                .context("could not run the SSH command")?;
        Ok(status)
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

    /// A reused master bypasses authentication. Keep different host aliases,
    /// configured logins, ports and keys separate even at the same LAN IP.
    #[cfg(unix)]
    fn mux_key(&self) -> Option<u64> {
        use std::hash::{DefaultHasher, Hash, Hasher};
        let mut hash = DefaultHasher::new();
        (
            self.ip,
            &self.ssh_host,
            &self.host_key_alias,
            &self.user,
            self.port,
            self.mux_config.as_ref()?,
        )
            .hash(&mut hash);
        Some(hash.finish())
    }

    /// Reuses a short-lived background OpenSSH ControlMaster socket on Unix so
    /// bursts of `cl run` calls avoid repeating full TCP+SSH handshakes.
    /// Spawns the master with null stdio so piped `capture()` calls never hang.
    #[cfg(unix)]
    async fn maybe_enable_mux(&mut self) {
        if std::env::var_os("CL_NO_SSH_MUX").is_some() {
            return;
        }
        let Some(sock) = self.mux_key().and_then(mux_socket_path) else {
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
        // Pass the command as a single argument. SSH hands it to the remote shell.
        ssh.arg("--").arg(&self.ssh_host).arg(&self.command);
        ssh
    }

    /// How to fix a failure of ssh itself.
    fn hint(&self, status: ExitStatus, stderr: &str) -> Option<String> {
        if stderr.contains("Python was not found; run without arguments") {
            return Some(format!(
                "`python` on {} is only the Microsoft Store shortcut. Use `py -3` instead.",
                self.name
            ));
        }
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
                "{name} refused {login}. Don't guess account names or look for keys. If the user \
                 has told you the account's name on {name}, pass it as `user`. Otherwise stop and \
                 ask them to save it in Computer Link's Terminal for {name}. The login must \
                 also work without a password prompt, with an SSH key."
            ));
        }
        None
    }
}

/// Wraps a remote command with optional `cwd` and explicit `shell`.
/// On Windows, `shell = "powershell"` uses `-EncodedCommand` (UTF-16LE Base64)
/// so quotes, pipes, and `$variables` never break under `cmd.exe`. A command
/// that is itself `powershell -Command "…"` is sent the same way.
pub(super) fn wrap_remote_command(
    os: &str,
    command: &str,
    cwd: Option<&str>,
    shell: Option<&str>,
) -> Result<Invocation> {
    let cwd = cwd.map(str::trim).filter(|s| !s.is_empty());
    if let Some(dir) = cwd {
        ensure!(
            !dir.contains(['\0', '\r', '\n']),
            "cwd must not contain NUL or newline characters"
        );
    }
    let is_windows = os.eq_ignore_ascii_case("windows");
    let mut shell_kind = shell.map(|s| s.trim().to_ascii_lowercase());
    let mut command = command;
    let nested = is_windows
        .then(|| powershell::nested_script(command))
        .flatten();
    if let Some(script) = &nested
        && matches!(
            shell_kind.as_deref(),
            None | Some("default" | "cmd" | "powershell")
        )
    {
        command = script;
        shell_kind = Some("powershell".to_owned());
    }

    match shell_kind.as_deref() {
        None | Some("default") => {
            if let Some(dir) = cwd {
                if is_windows {
                    Ok(format!("cd /d \"{}\" && {command}", dir.replace('"', "\"\"")).into())
                } else {
                    Ok(format!("cd {} && {command}", posix_quote(dir)).into())
                }
            } else {
                Ok(command.to_owned().into())
            }
        }
        Some("powershell") => {
            let mut script = String::new();
            if let Some(dir) = cwd {
                let ps_dir = format!("'{}'", dir.replace('\'', "''"));
                script.push_str(&format!("Set-Location -LiteralPath {ps_dir}; "));
            }
            script.push_str(command);
            let exe = if is_windows { "powershell.exe" } else { "pwsh" };
            Ok(powershell::invocation(exe, &script))
        }
        Some("cmd") => {
            ensure!(
                is_windows,
                "shell `cmd` is only supported on Windows targets"
            );
            if let Some(dir) = cwd {
                Ok(format!("cd /d \"{}\" && {command}", dir.replace('"', "\"\"")).into())
            } else {
                Ok(command.to_owned().into())
            }
        }
        Some("bash") | Some("sh") => {
            let bin = shell_kind.as_deref().unwrap();
            let inner = if let Some(dir) = cwd {
                format!("cd {} && {command}", posix_quote(dir))
            } else {
                command.to_owned()
            };
            let flag = if bin == "bash" { "-lc" } else { "-c" };
            let inline = format!("{bin} {flag} {}", posix_quote(&inner));
            let limit = if is_windows { 8000 } else { 64 * 1024 };
            if inline.len() <= limit {
                return Ok(inline.into());
            }
            let stdin_cmd = if bin == "bash" { "bash -l -s" } else { "sh -s" };
            let script = if let Some(dir) = cwd {
                format!("cd {} || exit $?\n{command}\n", posix_quote(dir))
            } else {
                format!("{command}\n")
            };
            Ok(Invocation {
                command: stdin_cmd.to_owned(),
                stdin: Some(script.into_bytes()),
            })
        }
        Some(other) => bail!("invalid shell `{other}`: use default, powershell, cmd, bash, or sh"),
    }
}

/// Cleans one stderr line from a non-interactive `cl run` PowerShell session,
/// stripping CLIXML envelopes only after `#< CLIXML` has been seen.
fn clean_stderr_line(text: &str, in_clixml: &mut bool) -> Option<String> {
    if text == "#< CLIXML" {
        *in_clixml = true;
        return None;
    }
    if text.contains("#< CLIXML") {
        *in_clixml = true;
        let cleaned = powershell::plain_errors(text);
        return (!cleaned.is_empty()).then_some(cleaned);
    }
    if *in_clixml && text.contains("<Objs ") {
        let cleaned = powershell::plain_errors(&format!("#< CLIXML\n{text}"));
        return (!cleaned.is_empty()).then_some(cleaned);
    }
    Some(format!("{text}\n"))
}

fn posix_quote(value: &str) -> String {
    if value.is_empty() {
        return "''".to_owned();
    }
    format!("'{}'", value.replace('\'', "'\\''"))
}

pub(super) fn encode_powershell_utf16le_base64(script: &str) -> String {
    let mut bytes = Vec::with_capacity(script.len() * 2);
    for unit in script.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    base64_encode(&bytes)
}

pub(super) fn base64_encode(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk[0]);
        let b1 = if chunk.len() > 1 {
            u32::from(chunk[1])
        } else {
            0
        };
        let b2 = if chunk.len() > 2 {
            u32::from(chunk[2])
        } else {
            0
        };
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 0x3f) as usize] as char);
        out.push(TABLE[((n >> 12) & 0x3f) as usize] as char);
        out.push(if chunk.len() > 1 {
            TABLE[((n >> 6) & 0x3f) as usize] as char
        } else {
            '='
        });
        out.push(if chunk.len() > 2 {
            TABLE[(n & 0x3f) as usize] as char
        } else {
            '='
        });
    }
    out
}

/// Builds a remote `mkdir` command for `send_files` when `create_dirs` is true.
pub(super) fn mkdir_command(os: &str, remote_dir: &str) -> Result<String> {
    let dir = remote_dir.trim();
    ensure!(!dir.is_empty(), "empty remote destination folder");
    ensure!(
        !dir.contains(['\0', '\r', '\n']),
        "remote destination folder must not contain NUL or newline characters"
    );
    if os.eq_ignore_ascii_case("windows") {
        let normalized =
            if let Some(rest) = dir.strip_prefix("~/").or_else(|| dir.strip_prefix("~\\")) {
                format!(r#"%USERPROFILE%\{}"#, rest.replace('/', "\\"))
            } else if dir == "~" {
                "%USERPROFILE%".to_owned()
            } else if dir.contains(':') || dir.starts_with("\\\\") {
                dir.replace('/', "\\")
            } else {
                format!(r#"%USERPROFILE%\{}"#, dir.replace('/', "\\"))
            };
        let ps_path = format!("'{}'", normalized.replace('\'', "''"));
        let script = format!(
            "$p = [Environment]::ExpandEnvironmentVariables({ps_path}); New-Item -ItemType Directory -Force -Path $p | Out-Null"
        );
        Ok(format!(
            "powershell.exe -NoProfile -NonInteractive -EncodedCommand {}",
            encode_powershell_utf16le_base64(&script)
        ))
    } else {
        let target = if let Some(rest) = dir.strip_prefix("~/") {
            format!("\"$HOME\"/{}", posix_quote(rest))
        } else if dir == "~" {
            "\"$HOME\"".to_owned()
        } else if dir.starts_with('/') {
            posix_quote(dir)
        } else {
            format!("\"$HOME\"/{}", posix_quote(dir))
        };
        Ok(format!("mkdir -p {target}"))
    }
}

/// Windows account names can hold spaces, and domain ones a backslash.
pub(super) fn check_user(user: &str) -> Result<()> {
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

pub(super) fn find<'a>(
    status: &'a tailnet::Status,
    device: &str,
) -> Result<(IpAddr, &'a tailnet::Node)> {
    let device = device.trim().trim_end_matches('.');
    ensure!(!device.is_empty(), "supply a device from list_devices");
    let requested_ip = device.parse::<IpAddr>().ok();
    let mut matches = status.hosts().filter(|node| match requested_ip {
        Some(ip) => node.tailscale_ips.contains(&ip),
        None => node.matches_name(device),
    });
    let node = matches.next().with_context(|| {
        let mut available: Vec<&str> = status.hosts().map(tailnet::Node::short_name).collect();
        available.sort_unstable();
        available.dedup();
        if available.is_empty() {
            format!("no owned Tailscale computer matches `{device}`; use list_devices")
        } else {
            format!(
                "no owned Tailscale computer matches `{device}` (available: {}); use list_devices",
                available.join(", ")
            )
        }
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
    input: Option<&[u8]>,
    stdout: &mut Captured,
    stderr: &mut Captured,
) -> Result<ExitStatus> {
    let mut child = command
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("could not start the OpenSSH client (ssh)")?;
    let stdin = child.stdin.take();
    let out = child.stdout.take().expect("stdout is piped");
    let err = child.stderr.take().expect("stderr is piped");
    let (status, (), (), ()) = tokio::try_join!(
        child.wait(),
        feed(stdin, input),
        read_output(out, stdout),
        read_output(err, stderr)
    )
    .context("could not collect SSH command output")?;
    Ok(status)
}

/// Writes `input` and closes the pipe. A command that ends without reading it
/// all has its own error to show.
async fn feed(pipe: Option<impl AsyncWrite + Unpin>, input: Option<&[u8]>) -> std::io::Result<()> {
    if let (Some(mut pipe), Some(input)) = (pipe, input) {
        let _ = pipe.write_all(input).await;
        let _ = pipe.shutdown().await;
    }
    Ok(())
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

/// Picks the SSH address for `name`: prefers a reachable wired Ethernet LAN IP
/// over Wi-Fi when `via` allows it, pinning `tailscale_ip` as `HostKeyAlias`
/// so OpenSSH checks the same trusted host key.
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
            let local = lan::addresses();
            let ranked = lan::routes_ranked(
                &local,
                &saved.addresses,
                &saved.wired_addresses,
                &saved.wifi_addresses,
            );
            if let Some(lan_ip) = probe_best_reachable(&ranked, port).await {
                let alias = tailscale_ip.or(saved.tailscale);
                return Ok((IpAddr::V4(lan_ip), alias));
            }
        }
        if matches!(via, Route::Lan | Route::LocalWifi) {
            bail!("no reachable LAN SSH address for `{name}` on port {port}");
        }
    }
    let ip =
        tailscale_ip.with_context(|| format!("{name} has no usable Tailscale address for SSH"))?;
    Ok((ip, None))
}

/// Probes candidate LAN SSH endpoints concurrently and returns the highest-tier
/// reachable address (wired Ethernet before Wi-Fi). If a lower-tier address
/// (e.g. Wi-Fi) answers first while a higher-tier wired Ethernet probe is still
/// in flight, waits up to [`LAN_SSH_PROBE_TIMEOUT`] for the wired probe.
async fn probe_best_reachable(routes: &[lan::RankedRoute], port: u16) -> Option<Ipv4Addr> {
    // Deduplicate remote IPs, keeping each IP's best (lowest) tier.
    let mut candidates: Vec<(Ipv4Addr, u8)> = Vec::new();
    for r in routes {
        if let Some(existing) = candidates.iter_mut().find(|(ip, _)| *ip == r.remote) {
            existing.1 = existing.1.min(r.tier);
        } else {
            candidates.push((r.remote, r.tier));
        }
    }
    if candidates.is_empty() {
        return None;
    }

    let mut set = tokio::task::JoinSet::new();
    let mut pending_tiers: Vec<u8> = candidates.iter().map(|(_, t)| *t).collect();
    for (ip, tier) in candidates {
        let addr = SocketAddr::new(IpAddr::V4(ip), port);
        set.spawn(async move {
            let ok = matches!(
                tokio::time::timeout(LAN_SSH_PROBE_TIMEOUT, TcpStream::connect(addr)).await,
                Ok(Ok(_))
            );
            (ip, tier, ok)
        });
    }

    let mut best: Option<(Ipv4Addr, u8)> = None;
    let deadline = tokio::time::Instant::now() + LAN_SSH_PROBE_TIMEOUT;
    loop {
        let next = match best {
            None => set.join_next().await,
            Some(_) => match tokio::time::timeout_at(deadline, set.join_next()).await {
                Ok(next) => next,
                Err(_) => break,
            },
        };
        let Some(joined) = next else { break };
        let Ok((ip, tier, ok)) = joined else {
            continue;
        };
        if let Some(pos) = pending_tiers.iter().position(|&p| p == tier) {
            pending_tiers.swap_remove(pos);
        }
        if ok && best.is_none_or(|(_, best_tier)| tier < best_tier) {
            best = Some((ip, tier));
        }
        if let Some((_, best_tier)) = best
            && pending_tiers.iter().all(|&p| p >= best_tier)
        {
            break;
        }
    }
    best.map(|(ip, _)| ip)
}

#[cfg(unix)]
fn mux_socket_path(hash: u64) -> Option<PathBuf> {
    use std::os::unix::fs::PermissionsExt;
    let dir = settings::data_dir().ok()?.join("ssh-mux");
    if std::fs::create_dir_all(&dir).is_err() {
        return None;
    }
    let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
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
    fn a_command_or_a_script_file_says_what_to_run() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("check.ps1");
        std::fs::write(&script, "\u{feff}Get-Date").unwrap();
        assert_eq!(
            command_or_script(None, Some(&script), None).unwrap(),
            ("Get-Date".to_owned(), Some("powershell".to_owned()))
        );
        assert!(command_or_script(None, None, None).is_err());
        assert!(command_or_script(Some("dir".into()), Some(&script), None).is_err());
        let unknown = dir.path().join("check.txt");
        std::fs::write(&unknown, "dir").unwrap();
        assert!(command_or_script(None, Some(&unknown), None).is_err());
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
            capture(&mut command, None, &mut out, &mut err),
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
            mux_config: None,
            user: Some("sam".into()),
            port: None,
            command: "ls".into(),
            stdin: None,
            powershell: false,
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
    fn lan_ssh_pins_tailscale_host_key_alias() {
        let remote = Remote {
            name: "room-pc".into(),
            ip: "10.77.0.2".parse().unwrap(),
            ssh_host: "room-pc".into(),
            host_key_alias: Some("100.84.147.92".into()),
            #[cfg(unix)]
            mux_config: Some(ResolvedSshConfig::default()),
            user: Some("sam".into()),
            port: None,
            command: "echo hi".into(),
            stdin: None,
            powershell: false,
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
        assert_eq!(&args[sep + 1..], ["room-pc", "echo hi"]);
    }

    #[test]
    fn ssh_config_precedence_keeps_the_right_host_and_port_over_lan() {
        let baseline =
            parse_ssh_config("user desk user\nport 22\nidentityfile ~/.ssh/id_ed25519\n");
        assert_eq!(baseline.user.as_deref(), Some("desk user"));
        let by_name = parse_ssh_config("user desk user\nport 22\nidentityfile ~/.ssh/home_key\n");
        let by_ip = parse_ssh_config("user work\nport 2222\nhostkeyalias work-host\n");
        let ts = Some("100.64.0.2".parse().unwrap());
        let choose = |name, config| {
            select_ssh_identity(
                name,
                ts,
                None,
                Some(baseline.clone()),
                Some(config),
                Some(by_ip.clone()),
            )
            .0
        };
        let id = choose("desk", by_name.clone());
        assert_eq!(id.ssh_host, "desk");
        assert_eq!(id.host_key_alias.as_deref(), Some("100.64.0.2"));
        let ip = choose("desk", baseline.clone());
        assert_eq!(ip.ssh_host, "100.64.0.2");
        assert_eq!(ip.host_key_alias.as_deref(), Some("work-host"));
        assert_eq!(ip.configured_port, Some(2222));
        for label in ["user@desk", "ssh://desk", "-desk", "display name"] {
            assert_eq!(choose(label, by_name.clone()), ip);
        }
    }

    #[test]
    fn host_key_alias_tracks_the_chosen_port_without_overriding_a_custom_alias() {
        let ip = Some("100.64.0.2".parse().unwrap());
        let choose = |port, config| {
            select_ssh_identity(
                "desk",
                ip,
                port,
                Some(ResolvedSshConfig::default()),
                Some(parse_ssh_config(config)),
                None,
            )
            .0
            .host_key_alias
            .unwrap()
        };
        assert_eq!(choose(None, "port 2222"), "[100.64.0.2]:2222");
        assert_eq!(choose(Some(22), "port 2222"), "100.64.0.2");
        assert_eq!(choose(Some(2200), "port 2222"), "[100.64.0.2]:2200");
        assert_eq!(choose(Some(2200), "hostkeyalias my-pc"), "my-pc");
    }

    #[cfg(unix)]
    #[test]
    fn disable_mux_falls_back_to_control_path_none() {
        let mut remote = Remote {
            name: "room-pc".into(),
            ip: "10.77.0.2".parse().unwrap(),
            ssh_host: "room-pc".into(),
            host_key_alias: Some("100.84.147.92".into()),
            mux_config: Some(ResolvedSshConfig::default()),
            user: Some("sam".into()),
            port: None,
            command: "echo hi".into(),
            stdin: None,
            powershell: false,
            mux_socket: Some(PathBuf::from("/tmp/cl-test-mux")),
        };
        let key = remote.mux_key().unwrap();
        remote
            .mux_config
            .as_mut()
            .unwrap()
            .identity_files
            .push("~/.ssh/work".into());
        assert_ne!(remote.mux_key(), Some(key));
        remote.mux_config = None;
        assert_eq!(remote.mux_key(), None);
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

    #[test]
    fn wrap_remote_command_supports_powershell_encoded_and_cwd() {
        let ps = wrap_remote_command(
            "windows",
            r#"Get-ChildItem | Select-Object -First 2"#,
            Some(r"C:\My Projects\App"),
            Some("powershell"),
        )
        .unwrap()
        .command;
        assert!(ps.starts_with("powershell.exe -NoProfile -NonInteractive -EncodedCommand "));
        let b64 = ps.rsplit_once(' ').unwrap().1;
        let expected_script = "Set-Location -LiteralPath 'C:\\My Projects\\App'; Get-ChildItem | Select-Object -First 2";
        assert_eq!(b64, encode_powershell_utf16le_base64(expected_script));
        // Spot-check standard RFC 4648 base64 vectors.
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");

        let unix = wrap_remote_command("linux", "ls -la", Some("/tmp/a b"), Some("bash"))
            .unwrap()
            .command;
        assert_eq!(unix, r#"bash -lc 'cd '\''/tmp/a b'\'' && ls -la'"#);

        let long_sh = "echo hi\n".repeat(1200);
        let win_sh =
            wrap_remote_command("windows", &long_sh, Some("/tmp/a b"), Some("bash")).unwrap();
        assert_eq!(win_sh.command, "bash -l -s");
        let stdin = String::from_utf8(win_sh.stdin.unwrap()).unwrap();
        assert!(stdin.starts_with("cd '/tmp/a b' || exit $?\n"), "{stdin}");
        assert!(stdin.contains(&long_sh));

        let huge_sh = "echo hi\n".repeat(10_000);
        let lin_sh = wrap_remote_command("linux", &huge_sh, None, Some("sh")).unwrap();
        assert_eq!(lin_sh.command, "sh -s");
        assert!(lin_sh.stdin.is_some());

        let mut in_clixml = false;
        assert_eq!(
            clean_stderr_line("<Objs plain", &mut in_clixml).as_deref(),
            Some("<Objs plain\n")
        );
        assert_eq!(clean_stderr_line("#< CLIXML", &mut in_clixml), None);
        assert_eq!(
            clean_stderr_line(
                "<Objs Version=\"1.1.0.1\"><S S=\"Error\">boom_x000A_</S></Objs>",
                &mut in_clixml
            )
            .as_deref(),
            Some("boom\n")
        );
        let mut same_line = false;
        assert_eq!(
            clean_stderr_line(
                "#< CLIXML<Objs Version=\"1.1.0.1\"><S S=\"Error\">same_x000A_</S></Objs>",
                &mut same_line
            )
            .as_deref(),
            Some("same\n")
        );

        assert!(wrap_remote_command("linux", "dir", None, Some("cmd")).is_err());
        assert!(wrap_remote_command("linux", "echo hi", None, Some("fish")).is_err());
    }

    #[test]
    fn mkdir_command_handles_windows_and_unix_paths() {
        let win = mkdir_command("windows", "cl-bench/e2e").unwrap();
        assert!(win.starts_with("powershell.exe -NoProfile -NonInteractive -EncodedCommand "));
        let lin = mkdir_command("linux", "~/work/out dir").unwrap();
        assert_eq!(lin, "mkdir -p \"$HOME\"/'work/out dir'");
    }

    #[test]
    fn powershell_outcome_keeps_silent_failures_failed_and_explains_empty_vs_present_stdout() {
        // Genuine silent failure (empty stdout, empty stderr, exit 1) stays failed
        // and does not tell the caller to judge by stdout.
        let silent = powershell_outcome(Some(1), "", "", false).unwrap();
        assert!(silent.failed);
        let hint = silent.hint.unwrap();
        assert!(hint.contains("no output"), "{hint}");
        assert!(!hint.contains("judge by stdout"), "{hint}");

        let whitespace = powershell_outcome(Some(1), " \r\n\t ", "", false).unwrap();
        assert!(whitespace.failed);

        // Exit 1 with real stdout and no stderr is not marked as a tool error.
        let with_output = powershell_outcome(Some(1), "Alpha.log line\r\n", "", false).unwrap();
        assert!(!with_output.failed);
        assert!(with_output.hint.unwrap().contains("judge by stdout"));

        // Non-empty stderr, truncated stderr, or other exit codes fall back to normal failure.
        assert_eq!(powershell_outcome(Some(1), "ok", "boom", false), None);
        assert_eq!(powershell_outcome(Some(1), "ok", "", true), None);
        assert_eq!(powershell_outcome(Some(2), "ok", "", false), None);
        assert_eq!(powershell_outcome(Some(0), "", "", false), None);
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn real_powershell_silent_failure_and_silenced_miss_are_classified_accurately() {
        async fn run_ps(script: &str) -> (Option<i32>, String, String, Option<PowerShellOutcome>) {
            let inv = powershell::invocation("powershell.exe", script);
            let mut cmd = Command::new("cmd.exe");
            cmd.args(["/d", "/c", &inv.command])
                .creation_flags(crate::CREATE_NO_WINDOW);
            let (mut out, mut err) = (Captured::default(), Captured::default());
            let status = capture(&mut cmd, inv.stdin.as_deref(), &mut out, &mut err)
                .await
                .unwrap();
            let stdout = out.text();
            let stderr = powershell::plain_errors(&err.text());
            let outcome = powershell_outcome(status.code(), &stdout, &stderr, err.truncated());
            (status.code(), stdout, stderr, outcome)
        }

        // Genuine silent failure: `exit 1` stays failed and does not say "judge by stdout".
        let (code, stdout, stderr, outcome) = run_ps("exit 1").await;
        assert_eq!(code, Some(1));
        assert!(stdout.trim().is_empty(), "{stdout:?}");
        assert!(stderr.trim().is_empty(), "{stderr:?}");
        let outcome = outcome.expect("exit 1 with empty streams should classify");
        assert!(outcome.failed);
        assert!(!outcome.hint.unwrap().contains("judge by stdout"));

        // Failing native command with no output also stays failed.
        let (code, _, _, outcome) = run_ps("cmd /c exit 2").await;
        assert_eq!(code, Some(1));
        assert!(outcome.unwrap().failed);

        // Silenced cmdlet miss after real output is not marked failed.
        let (code, stdout, stderr, outcome) = run_ps(
            "Write-Output 'alive'; Get-Process definitely_no_such_proc_cl_test -ErrorAction SilentlyContinue",
        )
        .await;
        assert_eq!(code, Some(1));
        assert!(stdout.contains("alive"), "{stdout:?}");
        assert!(stderr.trim().is_empty(), "{stderr:?}");
        let outcome = outcome.expect("silenced miss with stdout should classify");
        assert!(!outcome.failed);
        assert!(outcome.hint.unwrap().contains("judge by stdout"));

        // Explicit non-1 exit code falls through to standard failure handling.
        let (code, _, _, outcome) = run_ps("exit 2").await;
        assert_eq!(code, Some(2));
        assert_eq!(outcome, None);
    }

    #[test]
    fn delegated_windows_commands_stay_headless_without_schtasks() {
        for raw in [
            r#""C:\Program Files\Epic Games\UE_5.9\Engine\Binaries\Win64\UnrealEditor-Cmd.exe" Game.uproject -unattended"#,
            r#""C:\Apps\blender.exe" -b scene.blend -f 1"#,
            r#"C:\Tools\worker.exe --run"#,
        ] {
            let wrapped = wrap_remote_command("windows", raw, None, None)
                .unwrap()
                .command;
            assert_eq!(wrapped, raw);
            assert!(!wrapped.to_ascii_lowercase().contains("schtasks"));
        }
    }

    #[test]
    fn unknown_device_error_lists_available_computers() {
        let status: tailnet::Status = serde_json::from_value(json!({
            "Self": { "UserID": 7, "TailscaleIPs": ["100.64.0.1"] },
            "Peer": {
                "own": { "UserID": 7, "HostName": "wong2014-ms-7d14", "DNSName": "wong2014-ms-7d14.tail.ts.net.",
                         "TailscaleIPs": ["100.64.0.2"] },
            }
        }))
        .unwrap();
        let err = find(&status, "ubuntu").unwrap_err().to_string();
        assert!(
            err.contains("no owned Tailscale computer matches `ubuntu`"),
            "{err}"
        );
        assert!(err.contains("available: wong2014-ms-7d14"), "{err}");
    }

    #[tokio::test]
    async fn probe_best_reachable_prefers_wired_tier_over_wifi_tier() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        // Put an unreachable Wi-Fi candidate first and a reachable Ethernet
        // candidate second, plus verify lowest tier wins when multiple answer.
        let routes = vec![
            lan::RankedRoute {
                local: Ipv4Addr::LOCALHOST,
                remote: Ipv4Addr::new(127, 0, 0, 2),
                tier: 10,
                local_medium: Some(crate::traffic::Medium::WiFi),
            },
            lan::RankedRoute {
                local: Ipv4Addr::LOCALHOST,
                remote: Ipv4Addr::LOCALHOST,
                tier: 0,
                local_medium: Some(crate::traffic::Medium::Ethernet),
            },
        ];
        assert_eq!(
            probe_best_reachable(&routes, port).await,
            Some(Ipv4Addr::LOCALHOST)
        );
    }
}
