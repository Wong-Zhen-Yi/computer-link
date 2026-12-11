//! MCP `run_command` and `cl run`: a command on another computer, over SSH.
//! `jobs` uses the same connection for its scripts.

use std::collections::VecDeque;
use std::io::IsTerminal;
use std::net::IpAddr;
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::json;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{ChildStdin, Command};

use super::Reply;
use super::policy::Policy;
use crate::{settings, tailnet};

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
    pub(super) timeout_seconds: Option<u64>,
    #[serde(default)]
    pub(super) confirm: bool,
}

/// MCP `run_command`.
pub(super) async fn run_command(args: Args) -> Result<Reply> {
    let policy = Policy::of(&args.device).await?;
    let policy = policy.as_ref();
    Policy::anywhere(policy, "use start_job with `cwd`")?;
    Policy::confirm_command(policy, &args.command, args.confirm)?;
    run(args).await
}

pub(super) async fn run(args: Args) -> Result<Reply> {
    let timeout = args.timeout_seconds.unwrap_or(DEFAULT_TIMEOUT);
    ensure!(
        (1..=MAX_TIMEOUT).contains(&timeout),
        "timeout_seconds must be between 1 and {MAX_TIMEOUT}"
    );
    ensure!(!args.command.trim().is_empty(), "supply a command to run");
    let remote = Remote::find(&args.device, args.user, args.port).await?;
    let mut ssh = remote.ssh(BATCH, &remote.shell_command(args.command));
    #[cfg(windows)]
    ssh.creation_flags(crate::CREATE_NO_WINDOW);

    let mut stdout = Captured::default();
    let mut stderr = Captured::default();
    let limit = Duration::from_secs(timeout);
    let status = match tokio::time::timeout(
        limit,
        capture(&mut ssh, None, &mut stdout, &mut stderr),
    )
    .await
    {
        Ok(status) => Some(status?),
        Err(_) => None,
    };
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
) -> Result<i32> {
    ensure!(!command.trim().is_empty(), "supply a command to run");
    let remote = Remote::find(device, user, port).await?;
    let status = remote
        .ssh(terminal_options(), &remote.shell_command(command))
        .env("SSH_ASKPASS_REQUIRE", "never")
        .status()
        .await
        .context("could not start the OpenSSH client (ssh)")?;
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

/// Someone at a terminal can answer a password or host key prompt. An agent
/// or a script can't.
fn terminal_options() -> &'static [&'static str] {
    if std::io::stderr().is_terminal() {
        &["-oStrictHostKeyChecking=ask"]
    } else {
        BATCH
    }
}

/// How a script run by [`Remote::run_script`] ended.
pub struct ScriptOutput {
    pub status: ExitStatus,
    /// False when the login certainly failed, so nothing ran.
    pub reached: bool,
    /// Empty when the output went to this program's own.
    pub stdout: String,
    pub truncated: bool,
    pub stderr: String,
}

/// One of the user's computers, and how to sign in to it.
pub struct Remote {
    pub name: String,
    pub os: String,
    ip: IpAddr,
    pub user: Option<String>,
    port: Option<u16>,
}

impl Remote {
    pub async fn find(device: &str, user: Option<String>, port: Option<u16>) -> Result<Self> {
        let port = port.map(super::check_port).transpose()?;
        if let Some(user) = &user {
            check_user(user)?;
        }
        let status = tailnet::status().await?;
        let (ip, node) = find(&status, device)?;
        let name = node.short_name().to_owned();
        let user = match user {
            Some(user) => Some(user),
            None => settings::ssh_user(&name),
        };
        if let Some(user) = &user {
            check_user(user)?;
        }
        Ok(Self {
            name,
            os: node.os.clone(),
            ip,
            user,
            port,
        })
    }

    pub fn is_windows(&self) -> bool {
        self.os.eq_ignore_ascii_case("windows")
    }

    /// `command`, started on the desktop if it looks like a Windows GUI launch.
    fn shell_command(&self, command: String) -> String {
        if self.is_windows() && super::launch::windows_command_looks_like_gui(&command) {
            super::launch::windows_interactive_command(&command)
        } else {
            command
        }
    }

    /// Runs `script` there: for PowerShell on Windows, for `sh` elsewhere. It
    /// goes to the shell's standard input, so no shell on the way has to
    /// quote it. `attended` allows prompts in a terminal, and `show` sends
    /// its output to this program's own instead of keeping it.
    pub async fn run_script(
        &self,
        script: String,
        timeout: Option<Duration>,
        attended: bool,
        show: bool,
    ) -> Result<ScriptOutput> {
        let (shell, input) = if self.is_windows() {
            (windows_shell(), Input::Held(format!("{script}\n{END}\n")))
        } else {
            ("sh".to_owned(), Input::Whole(script))
        };
        let options = if attended { terminal_options() } else { BATCH };
        let mut ssh = self.ssh(options, &shell);
        ssh.env("SSH_ASKPASS_REQUIRE", "never");
        #[cfg(windows)]
        if !attended {
            ssh.creation_flags(crate::CREATE_NO_WINDOW);
        }
        let (mut stdout, mut stderr) = (Captured::default(), Captured::default());
        let running = async {
            if show {
                run_shown(&mut ssh, input).await
            } else {
                capture(&mut ssh, Some(input), &mut stdout, &mut stderr).await
            }
        };
        let status = match timeout {
            Some(limit) => tokio::time::timeout(limit, running)
                .await
                .with_context(|| {
                    format!("{} did not answer in {} s", self.name, limit.as_secs())
                })??,
            None => running.await?,
        };
        let mut stderr = stderr.text();
        let hint = self.hint(status, &stderr);
        let reached = hint.is_none()
            && !(status.code() == Some(255) && stderr.contains("ssh: connect to host"));
        if let Some(hint) = hint {
            stderr = hint;
        }
        Ok(ScriptOutput {
            status,
            reached,
            stdout: stdout.text(),
            truncated: stdout.truncated(),
            stderr,
        })
    }

    /// Refuses a computer whose SSH configuration opens ports of its own,
    /// which [`Self::forward`] would open too.
    pub async fn check_forwards(&self) -> Result<()> {
        let mut ssh = self.login(&[]);
        ssh.arg("-G").arg("--").arg(self.ip.to_string());
        #[cfg(windows)]
        ssh.creation_flags(crate::CREATE_NO_WINDOW);
        let output = ssh
            .stdin(Stdio::null())
            .output()
            .await
            .context("could not start the OpenSSH client (ssh)")?;
        ensure!(
            output.status.success(),
            "could not read the SSH configuration: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        let settings = String::from_utf8_lossy(&output.stdout);
        let opens = |line: &&str| {
            let name = line.split_whitespace().next().unwrap_or_default();
            ["localforward", "remoteforward", "dynamicforward"].contains(&name)
        };
        if let Some(line) = settings.lines().find(opens) {
            bail!(
                "your SSH configuration opens other ports on {} (`{}`), which would open too. \
                 Remove that first",
                self.name,
                line.trim()
            );
        }
        Ok(())
    }

    /// ssh that makes port `remote` of that computer's loopback address this
    /// computer's port `local`, reachable only from this computer.
    /// `attended` allows prompts in a terminal.
    pub fn forward(&self, local: u16, remote: u16, attended: bool) -> Command {
        let mut ssh = self.login(if attended { terminal_options() } else { BATCH });
        ssh.args([
            "-N",
            "-oExitOnForwardFailure=yes",
            "-oServerAliveInterval=15",
            "-oServerAliveCountMax=3",
            "-oGatewayPorts=no",
            "-L",
        ])
        .arg(format!("127.0.0.1:{local}:127.0.0.1:{remote}"))
        .arg("--")
        .arg(self.ip.to_string())
        .env("SSH_ASKPASS_REQUIRE", "never");
        ssh
    }

    fn ssh(&self, options: &[&str], command: &str) -> Command {
        let mut ssh = self.login(&["-oClearAllForwardings=yes"]);
        // Pass the command as a single argument. SSH hands it to the remote shell.
        ssh.args(options)
            .arg("--")
            .arg(self.ip.to_string())
            .arg(command);
        ssh
    }

    /// ssh with everything but where to go and what to do there.
    fn login(&self, options: &[&str]) -> Command {
        let mut ssh = Command::new("ssh");
        ssh.args([
            "-T",
            "-a",
            "-x",
            "-oConnectTimeout=5",
            "-oControlPath=none",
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
        ])
        .args(options)
        .arg(format!("-oHostName={}", self.ip));
        if let Some(user) = &self.user {
            ssh.arg("-l").arg(user);
        }
        if let Some(port) = self.port {
            ssh.arg("-p").arg(port.to_string());
        }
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

/// Windows account names can hold spaces, and domain ones a backslash.
fn check_user(user: &str) -> Result<()> {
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
    input: Option<Input>,
    stdout: &mut Captured,
    stderr: &mut Captured,
) -> Result<ExitStatus> {
    let mut child = command
        .stdin(match input {
            Some(_) => Stdio::piped(),
            None => Stdio::null(),
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("could not start the OpenSSH client (ssh)")?;
    let out = child.stdout.take().expect("stdout is piped");
    let err = child.stderr.take().expect("stderr is piped");
    let stdin = child.stdin.take();
    // Waiting closes standard input otherwise, so it comes after it's taken.
    let (status, _held, (), ()) = tokio::try_join!(
        child.wait(),
        write_input(stdin, input),
        read_output(out, stdout),
        read_output(err, stderr)
    )
    .context("could not collect SSH command output")?;
    Ok(status)
}

/// Like [`capture`], with the output going to this program's own.
async fn run_shown(command: &mut Command, input: Input) -> Result<ExitStatus> {
    let mut child = command
        .stdin(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("could not start the OpenSSH client (ssh)")?;
    let stdin = child.stdin.take();
    let (status, _held) = tokio::try_join!(child.wait(), write_input(stdin, Some(input)))
        .context("could not collect SSH command output")?;
    Ok(status)
}

/// What a script's shell reads.
enum Input {
    /// Ends where the script does.
    Whole(String),
    /// Stays open after it. OpenSSH on Windows now and then loses the end of
    /// standard input, and a shell waiting for it would wait forever.
    Held(String),
}

/// The line after a script for Windows.
const END: &str = "#computer-link-end#";

/// PowerShell that runs the script it reads, once [`END`] has arrived.
fn windows_shell() -> String {
    let bootstrap = format!(
        "$ProgressPreference = 'SilentlyContinue'
$lines = New-Object Collections.Generic.List[string]
while ($true) {{
    $line = [Console]::In.ReadLine()
    if ($null -eq $line) {{ [Console]::Error.WriteLine('the script was cut short'); exit 3 }}
    if ($line -ceq '{END}') {{ break }}
    $lines.Add($line)
}}
Invoke-Expression ($lines -join [char]10)"
    );
    // Encoded, so that neither cmd nor PowerShell, whichever the account's
    // shell is, changes it on the way.
    let utf16: Vec<u8> = bootstrap
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    format!(
        "powershell -NoProfile -NonInteractive -OutputFormat Text -EncodedCommand {}",
        crate::jobs::base64(&utf16)
    )
}

/// Writes `input`, and returns the pipe if it is to stay open.
async fn write_input(
    pipe: Option<ChildStdin>,
    input: Option<Input>,
) -> std::io::Result<Option<ChildStdin>> {
    let (Some(mut pipe), Some(input)) = (pipe, input) else {
        return Ok(None);
    };
    let (Input::Whole(text) | Input::Held(text)) = &input;
    // ssh that couldn't connect has closed it, and says why itself.
    let _ = pipe.write_all(text.as_bytes()).await;
    let _ = pipe.flush().await;
    Ok(matches!(input, Input::Held(_)).then_some(pipe))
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
    async fn a_held_script_needs_no_end_of_input() {
        let (mut out, mut err) = (Captured::default(), Captured::default());
        let mut command = Command::new("sh");
        command.args(["-c", "read line; echo got $line"]);
        let input = Some(Input::Held(format!("{END}\n")));
        let status = capture(&mut command, input, &mut out, &mut err).await;
        assert!(status.unwrap().success());
        assert_eq!(out.text(), format!("got {END}\n"));
        // Through cmd, which takes 8191 characters.
        assert!(windows_shell().len() < 4000);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_script_reaches_standard_input_whole() {
        let (mut out, mut err) = (Captured::default(), Captured::default());
        let script = format!("# {}\necho \"it's $((1 + 1))\"\n", "x".repeat(200_000));
        let mut command = Command::new("sh");
        let status = capture(&mut command, Some(Input::Whole(script)), &mut out, &mut err).await;
        assert!(status.unwrap().success());
        assert_eq!((out.text(), err.text()), ("it's 2\n".into(), "".into()));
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
            os: "linux".into(),
            ip: "100.64.0.2".parse().unwrap(),
            user: Some("sam".into()),
            port: None,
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
}
