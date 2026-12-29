//! MCP `launch_app`: prefer Computer Link hosting, fall back to SSH.

use std::net::{IpAddr, SocketAddr};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Result, bail, ensure};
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
    let name = requested_name(&args.device)?;
    let mut available = Vec::new();
    let devices = client::survey_matching(port, |short| {
        // Keep suggestions for a typo without probing the other computers.
        available.push(short.to_owned());
        may_match(short, name)
    })
    .await?;
    let device = find_device(&devices, name, available)?;

    if let Some(addr) = hosting_addr(device, port) {
        match client::request_launch(addr, args.program.clone(), args.args.clone()).await {
            Ok(()) => {
                return Reply::json(
                    &json!({
                        "via": "computer_link",
                        "device": device.name,
                        "program": args.program,
                        "args": args.args,
                    }),
                    false,
                );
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
        command: Some(command),
        script_file: None,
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
    Reply::json(
        &json!({
            "via": "ssh",
            "device": device.name,
            "program": args.program,
            "args": args.args,
            "ssh": serde_json::from_str::<serde_json::Value>(&ssh_reply.text).unwrap_or(json!(null)),
        }),
        false,
    )
}

/// The device as the caller named it, without outer spaces or a trailing dot.
fn requested_name(device: &str) -> Result<&str> {
    let name = device.trim().trim_end_matches('.');
    ensure!(!name.is_empty(), "supply a device from list_devices");
    Ok(name)
}

/// Whether `name` is a device's short name or that name's first label.
fn is_named(short_name: &str, name: &str) -> bool {
    short_name.eq_ignore_ascii_case(name)
        || short_name
            .split('.')
            .next()
            .is_some_and(|label| label.eq_ignore_ascii_case(name))
}

/// Whether the survey has to ask the device called `short_name`. The survey
/// filters by name only, so an IP address needs every device.
fn may_match(short_name: &str, name: &str) -> bool {
    name.parse::<IpAddr>().is_ok() || is_named(short_name, name)
}

/// Picks the one device `name` (from `requested_name`) stands for.
fn find_device<'a>(
    devices: &'a [client::Device],
    name: &str,
    mut available: Vec<String>,
) -> Result<&'a client::Device> {
    let requested_ip = name.parse().ok();
    let mut matches = devices.iter().filter(|d| match requested_ip {
        Some(ip) => d.address == Some(ip),
        None => is_named(&d.name, name),
    });
    let Some(device) = matches.next() else {
        if available.is_empty() {
            bail!("no owned Tailscale computer matches `{name}`; use list_devices");
        }
        available.sort_unstable();
        available.dedup();
        bail!(
            "no owned Tailscale computer matches `{name}` (available: {}); use list_devices",
            available.join(", ")
        );
    };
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

/// Runs `powershell -NoProfile -Command …` in the interactive Windows desktop.
/// Used exclusively by explicit `launch_app` calls — never by `cl run`,
/// `run_command`, or `cl pool` delegations.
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

    fn device(name: &str, address: &str) -> client::Device {
        client::Device {
            name: name.into(),
            os: "linux".into(),
            address: Some(address.parse().unwrap()),
            online: true,
            path: "direct".into(),
            lan_link: None,
            app: None,
            commit: None,
        }
    }

    /// The names `launch_app` would survey for `requested`.
    fn surveyed<'a>(names: &[&'a str], requested: &str) -> Vec<&'a str> {
        let name = requested_name(requested).unwrap();
        names
            .iter()
            .copied()
            .filter(|short| may_match(short, name))
            .collect()
    }

    #[test]
    fn requested_name_drops_spaces_and_trailing_dot_and_rejects_empty() {
        assert_eq!(requested_name("  desk-a. ").unwrap(), "desk-a");
        for empty in ["", "  ", ".", " . "] {
            let error = requested_name(empty).unwrap_err().to_string();
            assert!(error.contains("supply a device"), "{error}");
        }
    }

    #[test]
    fn survey_asks_only_the_named_device() {
        let names = ["desk-a", "desk-ab", "my-desk-a", "Mac.local", "mac-mini"];
        assert_eq!(surveyed(&names, "DESK-A"), ["desk-a"]);
        assert_eq!(surveyed(&names, " desk-a. "), ["desk-a"]);
        assert_eq!(surveyed(&names, "mac"), ["Mac.local"]);
        assert_eq!(surveyed(&names, "mac.LOCAL"), ["Mac.local"]);
        for partial in ["desk", "esk-a", "local", "mac.loc", "desk-a.example.ts.net"] {
            assert!(surveyed(&names, partial).is_empty(), "{partial}");
        }
    }

    #[test]
    fn ip_address_keeps_the_full_survey() {
        let names = ["desk-a", "desk-b"];
        assert_eq!(surveyed(&names, " 100.64.0.2 "), names);
        assert_eq!(surveyed(&names, "fd7a:115c:a1e0::2"), names);

        let devices = [
            device("desk-a", "100.64.0.1"),
            device("desk-b", "100.64.0.2"),
        ];
        assert_eq!(
            find_device(&devices, "100.64.0.2", vec![]).unwrap().name,
            "desk-b"
        );
    }

    #[test]
    fn duplicate_names_are_all_surveyed_and_refused() {
        assert_eq!(
            surveyed(&["mac.local", "MAC", "desk-a"], "mac"),
            ["mac.local", "MAC"]
        );
        let devices = [
            device("mac.local", "100.64.0.1"),
            device("MAC", "100.64.0.2"),
        ];
        let error = find_device(&devices, "mac", vec![])
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("multiple computers match `mac`"), "{error}");
    }

    #[test]
    fn unknown_name_suggests_unprobed_computers_once_in_order() {
        let available = vec!["desk-b".into(), "desk-a".into(), "desk-b".into()];
        let error = find_device(&[], "desk-a.example.ts.net", available)
            .err()
            .unwrap()
            .to_string();
        assert!(error.contains("(available: desk-a, desk-b)"), "{error}");
    }

    #[test]
    fn ssh_launch_command_uses_interactive_task_only_for_explicit_launch_app() {
        let win = ssh_launch_command("windows", r"C:\Apps\demo.exe", &["--flag".into()]).unwrap();
        assert!(win.contains("schtasks /Create"), "{win}");
        assert!(win.contains("/IT"), "{win}");
        assert!(win.contains("-WindowStyle Hidden"), "{win}");
        assert!(
            win.contains("Start-Process -FilePath 'C:\\Apps\\demo.exe'"),
            "{win}"
        );
    }

    #[test]
    fn linux_launch_uses_nohup() {
        let cmd = ssh_launch_command("linux", "/usr/bin/xcalc", &[]).unwrap();
        assert!(cmd.contains("nohup"));
        assert!(cmd.contains("/usr/bin/xcalc"));
    }
}
