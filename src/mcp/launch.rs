//! MCP `launch_app`: prefer Computer Link hosting, fall back to SSH.

use std::net::SocketAddr;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;
use serde_json::json;

use super::ssh;
use super::{Reply, check_port, default_port};
use crate::client;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Args {
    device: String,
    program: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default = "default_port")]
    port: u16,
    user: Option<String>,
    #[serde(default)]
    timeout_seconds: Option<u64>,
}

pub(super) async fn run(args: Args) -> Result<Reply> {
    ensure!(
        !args.program.trim().is_empty(),
        "supply a program to launch"
    );
    ensure!(args.args.len() <= 64, "too many arguments (max 64)");
    let port = check_port(args.port)?;
    let devices = client::survey(port).await?;
    let device = find_device(&devices, &args.device)?;

    if let Some(addr) = hosting_addr(device, port) {
        match client::request_launch(addr, args.program.clone(), args.args.clone()).await {
            Ok(()) => {
                return Reply::ok(serde_json::to_string_pretty(&json!({
                    "via": "computer_link",
                    "device": device.name,
                    "program": args.program,
                    "args": args.args,
                }))?);
            }
            Err(client::LaunchError::Unknown(e)) => bail!(
                "{} may or may not have started {}: {e:#}. Check there before trying again.",
                device.name,
                args.program
            ),
            Err(client::LaunchError::NotStarted(e)) => {
                log::warn!(
                    "host launch on {} failed ({e:#}); falling back to SSH",
                    device.name
                );
            }
        }
    }

    let command = ssh_launch_command(&device.os, &args.program, &args.args)?;
    let ssh_reply = ssh::run(ssh::Args {
        device: args.device,
        command,
        user: args.user,
        port: None,
        via: None,
        cwd: None,
        shell: None,
        timeout_seconds: args.timeout_seconds.or(Some(60)),
    })
    .await?;
    if ssh_reply.failed {
        return Ok(ssh_reply);
    }
    Reply::ok(serde_json::to_string_pretty(&json!({
        "via": "ssh",
        "device": device.name,
        "program": args.program,
        "args": args.args,
        "ssh": serde_json::from_str::<serde_json::Value>(&ssh_reply.text).unwrap_or(json!(null)),
    }))?)
}

fn find_device<'a>(devices: &'a [client::Device], name: &str) -> Result<&'a client::Device> {
    let name = name.trim().trim_end_matches('.');
    ensure!(!name.is_empty(), "supply a device from list_devices");
    let requested_ip = name.parse().ok();
    let mut matches = devices.iter().filter(|d| match requested_ip {
        Some(ip) => d.address == Some(ip),
        None => {
            d.name.eq_ignore_ascii_case(name)
                || d.name
                    .split('.')
                    .next()
                    .is_some_and(|short| short.eq_ignore_ascii_case(name))
        }
    });
    let device = matches.next().with_context(|| {
        format!("no owned Tailscale computer matches `{name}`; use list_devices")
    })?;
    ensure!(
        matches.next().is_none(),
        "multiple computers match `{name}`; use a MagicDNS name or Tailscale IP"
    );
    Ok(device)
}

fn hosting_addr(device: &client::Device, port: u16) -> Option<SocketAddr> {
    let app = device.app.as_deref()?;
    if !app.starts_with("hosting") {
        return None;
    }
    Some(SocketAddr::new(device.address?, port))
}

/// Builds a remote shell command that starts a GUI program in the interactive session.
pub(super) fn ssh_launch_command(os: &str, program: &str, args: &[String]) -> Result<String> {
    if os.eq_ignore_ascii_case("windows") {
        let mut ps = format!("Start-Process -FilePath {}", ps_quote(program));
        if !args.is_empty() {
            let list = args
                .iter()
                .map(|a| ps_quote(a))
                .collect::<Vec<_>>()
                .join(",");
            ps.push_str(" -ArgumentList ");
            ps.push_str(&list);
        }
        Ok(windows_interactive_powershell(&ps))
    } else if os.eq_ignore_ascii_case("macos") || os.eq_ignore_ascii_case("darwin") {
        let mut cmd = String::from("open");
        if program.contains('/') || program.starts_with('.') {
            cmd.push(' ');
            cmd.push_str(&sh_quote(program));
        } else {
            cmd.push_str(" -a ");
            cmd.push_str(&sh_quote(program));
        }
        if !args.is_empty() {
            cmd.push_str(" --args");
            for arg in args {
                cmd.push(' ');
                cmd.push_str(&sh_quote(arg));
            }
        }
        Ok(cmd)
    } else {
        let mut cmd = format!("nohup {} ", sh_quote(program));
        for arg in args {
            cmd.push_str(&sh_quote(arg));
            cmd.push(' ');
        }
        cmd.push_str("</dev/null >/dev/null 2>&1 &");
        Ok(cmd)
    }
}

/// True when a Windows remote command is trying to start a GUI app rather than
/// run a short shell pipeline or headless CLI tool.
pub(super) fn windows_command_looks_like_gui(command: &str) -> bool {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    let waits = lower.contains(" /wait")
        || lower.contains("-wait")
        || lower.contains("&&")
        || lower.contains('|');
    if lower.contains("start-process")
        || lower.contains("cmd /c start")
        || lower.contains("cmd.exe /c start")
        || lower.starts_with("start ")
        || lower.starts_with("start\"")
    {
        return !waits;
    }
    if waits || has_headless_cli_flag(&lower) {
        return false;
    }
    let head = first_command_token(&lower);
    let stem = command_stem(head);
    if is_cli_tool_stem(stem) {
        return false;
    }
    head.ends_with(".exe") || head.ends_with(".msc") || head.ends_with(".lnk")
}

/// Extracts the first whitespace- or quote-delimited token of a Windows command.
fn first_command_token(command: &str) -> &str {
    let trimmed = command.trim_start();
    if let Some(rest) = trimmed.strip_prefix('"') {
        rest.split('"').next().unwrap_or("")
    } else if let Some(rest) = trimmed.strip_prefix('\'') {
        rest.split('\'').next().unwrap_or("")
    } else {
        trimmed.split_whitespace().next().unwrap_or("")
    }
}

/// Basename without path prefixes or `.exe`/`.cmd`/`.bat` extension.
fn command_stem(token: &str) -> &str {
    let base = token.rsplit(['\\', '/']).next().unwrap_or(token);
    base.strip_suffix(".exe")
        .or_else(|| base.strip_suffix(".cmd"))
        .or_else(|| base.strip_suffix(".bat"))
        .unwrap_or(base)
}

fn has_headless_cli_flag(lower: &str) -> bool {
    lower.split_whitespace().any(|tok| {
        matches!(
            tok.trim_matches(['"', '\'']),
            "-b" | "--background" | "--headless" | "--version" | "--help" | "-h"
        )
    })
}

fn is_cli_tool_stem(stem: &str) -> bool {
    matches!(
        stem,
        "powershell"
            | "pwsh"
            | "cmd"
            | "python"
            | "python3"
            | "py"
            | "uv"
            | "node"
            | "npm"
            | "npx"
            | "bob"
            | "ffmpeg"
            | "ffprobe"
            | "magick"
            | "gltfpack"
            | "gltf-transform"
            | "git"
            | "cargo"
            | "rustc"
            | "g++"
            | "gcc"
            | "clang"
            | "clang++"
            | "cl"
            | "winget"
            | "nvidia-smi"
            | "schtasks"
            | "robocopy"
            | "tar"
            | "curl"
            | "ssh"
            | "where"
            | "whoami"
            | "hostname"
            | "tasklist"
            | "taskkill"
    ) || stem.starts_with("python3.")
}

/// Runs `powershell -NoProfile -Command …` in the interactive Windows desktop.
pub(super) fn windows_interactive_powershell(ps_command: &str) -> String {
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let task = format!("ClGuiLaunch{stamp}");
    let tr = format!(
        "powershell.exe -NoProfile -WindowStyle Hidden -Command {}",
        cmd_quote(ps_command)
    );
    format!(
        "schtasks /Create /TN {task} /TR {tr} /SC ONCE /ST 00:00 /RL LIMITED /F /IT >nul & \
         schtasks /Run /TN {task} >nul & \
         schtasks /Delete /TN {task} /F >nul",
        tr = cmd_quote(&tr),
    )
}

/// Wraps an arbitrary Windows cmd/PowerShell string for the interactive desktop.
pub(super) fn windows_interactive_command(command: &str) -> String {
    // Feed the original command to cmd.exe so both cmd and PowerShell snippets work.
    windows_interactive_powershell(&format!(
        "Start-Process -FilePath cmd.exe -ArgumentList '/c',{}",
        ps_quote(command)
    ))
}

fn sh_quote(value: &str) -> String {
    if value.is_empty() {
        return "''".into();
    }
    if value
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b"-_./:@".contains(&b))
    {
        return value.to_owned();
    }
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn ps_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn cmd_quote(value: &str) -> String {
    format!("\"{}\"", value.replace('"', "\"\""))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_windows_gui_commands() {
        assert!(windows_command_looks_like_gui(
            r#"Start-Process -FilePath "C:\Apps\T3 Code (Nightly).exe""#
        ));
        assert!(windows_command_looks_like_gui(
            r#"cmd /c start "" "C:\Apps\foo.exe""#
        ));
        assert!(windows_command_looks_like_gui(
            r#""C:\Users\Wong Remote Box\AppData\Local\Programs\t3code\T3 Code (Nightly).exe""#
        ));
        assert!(!windows_command_looks_like_gui("whoami && hostname"));
        assert!(!windows_command_looks_like_gui(
            "powershell -NoProfile -Command Get-Process"
        ));
        assert!(!windows_command_looks_like_gui(
            r#"powershell -NoProfile -Command "& 'C:\Apps\blender.exe' --version""#
        ));
        assert!(!windows_command_looks_like_gui(
            r#""C:\Apps\blender.exe" -b scene.blend -f 1"#
        ));
        assert!(!windows_command_looks_like_gui(
            r#"blender.exe --background --python render.py"#
        ));
        assert!(!windows_command_looks_like_gui(
            r#"python3.exe worker.py --render"#
        ));
        assert!(!windows_command_looks_like_gui(
            r#"ffmpeg.exe -i in.mp4 out.mp4"#
        ));
        assert!(!windows_command_looks_like_gui(
            r#"bob.exe --render out.png part.pipe"#
        ));
        assert!(windows_command_looks_like_gui(r#"notepad.exe"#));
    }

    #[test]
    fn linux_launch_uses_nohup() {
        let cmd = ssh_launch_command("linux", "/usr/bin/xcalc", &[]).unwrap();
        assert!(cmd.contains("nohup"));
        assert!(cmd.contains("/usr/bin/xcalc"));
    }

    #[test]
    fn windows_launch_uses_interactive_task() {
        let cmd = ssh_launch_command("windows", r"C:\Windows\System32\notepad.exe", &[]).unwrap();
        assert!(cmd.contains("schtasks"));
        assert!(cmd.contains("/IT"));
        assert!(cmd.contains("notepad.exe"));
    }
}
