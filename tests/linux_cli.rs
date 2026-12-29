#![cfg(target_os = "linux")]

use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

const BIN: &str = env!("CARGO_BIN_EXE_computer-link");

fn cli(home: &Path, program: &str) -> Command {
    let mut command = Command::new(program);
    command
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_RUNTIME_DIR", home)
        .env("RUST_LOG", "computer_link=info")
        // `cl config` checks/registers Computer Link with Claude Code, Codex, and T3 Code.
        // Keep all of them in the temporary home.
        .env_remove("CHROME_CONFIG_HOME")
        .env_remove("CHROME_USER_DATA_DIR")
        .env_remove("CLAUDE_CONFIG_DIR")
        .env_remove("CODEX_HOME")
        .env_remove("T3_HOME")
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("WAYLAND_SOCKET");
    command
}

fn assert_success(output: Output) {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

/// Runs `cl config` without a terminal, so it changes only Computer Link's own files.
fn config(home: &Path, args: &[&str]) -> Output {
    let output = cli(home, BIN).arg("config").args(args).output().unwrap();
    println!("{}", String::from_utf8_lossy(&output.stdout));
    println!("{}", String::from_utf8_lossy(&output.stderr));
    output
}

#[test]
fn local_computer_use_session_checks_app_permission_without_a_device() {
    let home = tempfile::tempdir().unwrap();
    let output = cli(home.path(), BIN)
        .args(["computer-use", "session", "gedit"])
        .output()
        .unwrap();
    let answer: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(answer["failed"], true);
    assert!(
        answer["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("not allowed agents to use gedit"),
        "{answer}"
    );
}

#[test]
fn background_grants_do_not_allow_real_input_and_deny_revokes_both_modes() {
    use serde_json::json;
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join("data/computer-link");
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("host.json");
    fs::write(&path, json!({"computer_use_apps":["*"]}).to_string()).unwrap();
    let run = |args: &[&str]| {
        cli(home.path(), BIN)
            .arg("computer-use")
            .args(args)
            .output()
            .unwrap()
    };
    let denied = run(&["session", "gedit", "--foreground"]);
    let answer: serde_json::Value = serde_json::from_slice(&denied.stdout).unwrap();
    assert!(
        answer["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("foreground access to gedit is off")
    );
    assert!(
        !run(&["allow", "--all", "--foreground", "--yes"])
            .status
            .success()
    );
    fs::write(
        &path,
        json!({"computer_use_apps":["gedit","other"],"foreground_apps":["gedit","other"]})
            .to_string(),
    )
    .unwrap();
    let settings =
        || serde_json::from_slice::<serde_json::Value>(&fs::read(&path).unwrap()).unwrap();
    assert_success(run(&["deny", "gedit"]));
    let updated = settings();
    assert_eq!(updated["computer_use_apps"], json!(["other"]));
    assert_eq!(updated["foreground_apps"], json!(["other"]));
    assert_success(run(&["off"]));
    let updated = settings();
    assert_eq!(updated["computer_use_apps"], json!([]));
    assert_eq!(updated["foreground_apps"], json!([]));
}

#[test]
fn mcp_answers_over_stdio() {
    use std::io::Write;
    let home = tempfile::tempdir().unwrap();
    let mut child = cli(home.path(), BIN)
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    for message in [
        r#"{"jsonrpc":"2.0","id":"probe","method":"server/discover","params":{"_meta":{"io.modelcontextprotocol/protocolVersion":"2026-07-28","io.modelcontextprotocol/clientInfo":{"name":"probe-client","version":"1"},"io.modelcontextprotocol/clientCapabilities":{}}}}"#,
        r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}"#,
        r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
        r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
        // Fails before connecting to anything.
        r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"nope","arguments":{"device":"pc"}}}"#,
        "not json",
    ] {
        writeln!(stdin, "{message}").unwrap();
    }
    // Closing stdin ends the server, so first wait for the call's result.
    let log = home.path().join("data/computer-link/mcp-commands.jsonl");
    assert!(wait_until(|| {
        std::fs::read_to_string(&log).is_ok_and(|text| text.contains("unknown tool"))
    }));
    drop(stdin);
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success());
    let mut lines: Vec<serde_json::Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).expect("stdout must hold only JSON-RPC"))
        .collect();
    let probe = lines.iter().find(|line| line["id"] == "probe").unwrap();
    assert_eq!(probe["result"]["resultType"], "complete", "{probe}");
    assert_eq!(probe["result"]["supportedVersions"][0], "2026-07-28");
    // The call runs on its own thread, so its answer can come at any point.
    lines.retain(|line| line["id"] == 1 || line["id"] == 2);
    assert_eq!(lines.len(), 2, "{lines:?}");
    assert_eq!(lines[0]["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(lines[1]["id"], 2);
    let tools = lines[1]["result"]["tools"].as_array().unwrap();
    let command = tools
        .iter()
        .find(|tool| tool["name"] == "run_command")
        .unwrap();
    // Either `command` or `script_file` says what to run.
    assert_eq!(
        command["inputSchema"]["required"],
        serde_json::json!(["device"])
    );
    assert!(command["inputSchema"]["properties"]["script_file"].is_object());
    let monitors = tools
        .iter()
        .find(|tool| tool["name"] == "list_monitors")
        .unwrap();
    assert_eq!(monitors["inputSchema"]["type"], "object");

    // Everything the agent sent is in the log.
    let show = |args: &[&str]| {
        let output = cli(home.path(), BIN)
            .args(["mcp", "log"])
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap()
    };
    let calls = show(&[]);
    assert_eq!(calls.lines().count(), 1, "{calls}");
    assert!(
        calls.contains(r#"test 1  nope  {"device":"pc"}  FAILED"#),
        "{calls}"
    );
    let all = show(&["--all"]);
    assert_eq!(all.lines().count(), 6, "{all}");
    assert!(all.contains("probe-client 1  server/discover  ok"), "{all}");
    let json: serde_json::Value = serde_json::from_str(&show(&["--json"])).unwrap();
    assert_eq!(json["result"]["ok"], false);
}

#[test]
fn config_installs_a_stable_terminal_command() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    fs::set_permissions(home, fs::Permissions::from_mode(0o700)).unwrap();
    let link = home.join(".local/bin/cl");
    let data = home.join("data/computer-link");
    let installed = data.join("bin/computer-link");
    let startup = home.join("config/autostart");
    let phone_startup = startup.join("computer-link-power.desktop");
    let desktop_startup = startup.join("computer-link-host.desktop");
    let launcher_startup = startup.join("computer-link.desktop");
    // Opt in to phone power while keeping desktop hosting off.
    fs::create_dir_all(&data).unwrap();
    fs::write(
        data.join("host.json"),
        br#"{"autostart":false,"power_agent":true}"#,
    )
    .unwrap();
    fs::create_dir_all(link.parent().unwrap()).unwrap();
    symlink(BIN, &link).unwrap();

    let check = config(home, &["--check"]);
    assert!(
        !check.status.success(),
        "a missing install should fail the check"
    );
    assert!(String::from_utf8_lossy(&check.stdout).contains("Install"));
    assert!(!installed.exists(), "--check must not install");

    config(home, &[]);
    assert_eq!(fs::read_link(&link).unwrap(), installed);
    assert!(
        fs::read_to_string(&phone_startup)
            .unwrap()
            .contains("power-agent --background")
    );
    assert!(!desktop_startup.exists(), "hosting at sign-in is off");
    assert!(
        !launcher_startup.exists(),
        "setup doesn't add a launcher sign-in entry"
    );
    let rerun = config(home, &["--check"]);
    assert!(String::from_utf8_lossy(&rerun.stdout).contains(&format!(
        "[ ok ] Install            {}",
        installed.display()
    )));
    let path = std::env::join_paths([link.parent().unwrap(), Path::new("/usr/bin")]).unwrap();
    assert_success(
        cli(home, "sh")
            .env("PATH", path)
            .args(["-c", "cl --version"])
            .output()
            .unwrap(),
    );
    // A launcher sign-in entry for the installed copy goes with it.
    fs::write(
        &launcher_startup,
        format!(
            "[Desktop Entry]\nType=Application\nExec=\"{}\" --skip-checks\n",
            installed.display()
        ),
    )
    .unwrap();
    assert_success(cli(home, BIN).arg("uninstall").output().unwrap());
    assert!(link.symlink_metadata().is_err());
    assert!(!installed.exists());
    assert!(!phone_startup.exists());
    assert!(!launcher_startup.exists());

    fs::write(&link, b"another program").unwrap();
    config(home, &[]);
    assert!(installed.exists());
    assert_success(cli(home, BIN).arg("uninstall").output().unwrap());
    assert_eq!(fs::read(&link).unwrap(), b"another program");

    fs::remove_file(&link).unwrap();
    config(home, &[]);
    assert_eq!(fs::read_link(&link).unwrap(), installed);
}

#[test]
fn setup_and_uninstall_clean_up_only_the_legacy_companion() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    fs::set_permissions(home, fs::Permissions::from_mode(0o700)).unwrap();
    let dir = home.join("config/google-chrome/NativeMessagingHosts");
    fs::create_dir_all(&dir).unwrap();
    let manifest = dir.join("com.computer_link.companion.json");
    let wrapper = dir.join("com.computer_link.companion.sh");
    let other = dir.join("other.json");
    fs::write(&other, "other").unwrap();
    for command in ["config", "uninstall"] {
        fs::write(&manifest, "{}").unwrap();
        fs::write(&wrapper, "#!/bin/sh").unwrap();
        config(home, &["--check"]);
        assert!(manifest.exists() && wrapper.exists());
        let result = cli(home, BIN).arg(command).output().unwrap();
        if command == "uninstall" {
            assert_success(result);
        }
        assert!(!manifest.exists() && !wrapper.exists());
        assert_eq!(fs::read_to_string(&other).unwrap(), "other");
    }
}

#[test]
fn headless_terminal_shows_help_and_reports_gui_requirement() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let bare = cli(home, BIN).output().unwrap();
    assert!(String::from_utf8_lossy(&bare.stdout).contains("Usage: cl"));
    assert_success(bare);

    for args in [
        vec!["gui"],
        vec!["restart"],
        vec!["connect", "unknown-device"],
    ] {
        let output = cli(home, BIN).args(args).output().unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("graphical session"));
    }
}

/// Kills the process when the test ends, even if it fails.
struct Running(Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn wait_until(done: impl FnMut() -> bool) -> bool {
    wait_within(Duration::from_secs(20), done)
}

fn wait_within(limit: Duration, mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if done() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
}

#[test]
fn managed_host_exits_for_a_replacement_when_idle() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let bin_dir = home.join("bin");
    fs::create_dir(&bin_dir).unwrap();
    let exe = bin_dir.join("computer-link");
    let staged = bin_dir.join("replacement");
    // Rename affects only the temporary path, never Cargo's running binary.
    if fs::hard_link(BIN, &exe).is_err() {
        // Copy in another process. A test starting a child at this moment would
        // hand it our open file, and Linux won't run a program open for writing.
        let copied = Command::new("cp").arg(BIN).arg(&exe).status().unwrap();
        assert!(copied.success());
    }
    fs::write(&staged, b"replacement").unwrap();
    let port = std::net::UdpSocket::bind(("127.0.0.1", 0))
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
        .to_string();
    let log = home.join("host.log");
    let mut host = Running(
        cli(home, exe.to_str().unwrap())
            .args(["host", "--managed", "--port", &port])
            .env("PATH", home)
            .env("COMPUTER_LINK_REPLACEMENT_LOOK_MS", "100")
            .stderr(File::create(&log).unwrap())
            .spawn()
            .unwrap(),
    );
    let read_log = || fs::read_to_string(&log).unwrap_or_default();
    assert!(
        wait_until(|| {
            read_log().contains("hosting with Computer Link")
                || host.0.try_wait().unwrap().is_some()
        }) && read_log().contains("hosting with Computer Link"),
        "host did not start: {}",
        read_log()
    );
    fs::rename(staged, exe).unwrap();
    let mut exit = None;
    // An idle host looks for a replacement every 30 seconds, or as often as
    // the variable above says.
    assert!(
        wait_until(|| {
            exit = host.0.try_wait().unwrap();
            exit.is_some()
        }),
        "host did not yield to its supervisor: {}",
        read_log()
    );
    assert_eq!(exit.unwrap().code(), Some(75), "{}", read_log());
}

fn lock_file(path: &Path) -> File {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(path)
        .unwrap()
}

#[test]
#[ignore = "requires Xvfb"]
fn restart_reopens_the_launcher_and_a_second_launch_reuses_it() {
    let mut xvfb = Command::new("Xvfb")
        .args(["-displayfd", "1", "-nolisten", "tcp"])
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("Xvfb is not installed");
    let mut display = String::new();
    BufReader::new(xvfb.stdout.take().unwrap())
        .read_line(&mut display)
        .unwrap();
    let _xvfb = Running(xvfb);
    let display = format!(":{}", display.trim());

    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let data = home.join("data/computer-link");
    let gui = |args: &[&str]| {
        let mut command = cli(home, BIN);
        command
            .args(args)
            .env("DISPLAY", &display)
            .env("LIBGL_ALWAYS_SOFTWARE", "1");
        command
    };
    let instance_held = || lock_file(&data.join("launcher.lock")).try_lock().is_err();

    let ready = home.join("ready");
    let first = gui(&["gui", "--ready-file", ready.to_str().unwrap()])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut first = Running(first);
    assert!(wait_until(|| ready.exists()), "the launcher did not start");

    let second = gui(&["gui"]).output().unwrap();
    assert!(String::from_utf8_lossy(&second.stderr).contains("already open"));
    assert_success(second);
    assert!(
        first.0.try_wait().unwrap().is_none(),
        "a second launch closed the first"
    );

    // Returns once the new launcher is open, without waiting for it to close.
    assert_success(gui(&["restart"]).output().unwrap());
    assert!(
        first.0.try_wait().unwrap().is_some(),
        "the old launcher is still open"
    );
    assert!(
        data.join("app.ron").exists(),
        "the old launcher did not save preferences"
    );
    std::thread::sleep(Duration::from_secs(2));
    assert!(instance_held(), "the new launcher did not stay open");

    // Ask the detached launcher to close, the same way `cl restart` does.
    let restart = lock_file(&data.join("launcher-restart.lock"));
    restart.lock().unwrap();
    assert!(
        wait_until(|| !instance_held()),
        "the new launcher ignored the restart request"
    );
    // Opening the GUI on a fresh HOME must not silently install the `cl`
    // command, copy the binary, write host.json, or spawn power-agent.
    assert!(
        !home.join(".local/bin/cl").exists(),
        "GUI silently installed ~/.local/bin/cl"
    );
    assert!(
        !data.join("bin/computer-link").exists(),
        "GUI silently copied binary to data/bin"
    );
    assert!(
        !data.join("host.json").exists(),
        "GUI silently created host.json"
    );
    assert!(
        !data.join("phone-power-status.json").exists(),
        "GUI silently spawned power-agent"
    );
}

#[test]
fn trust_cli_toggles_require_approval_and_manages_pending_devices() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let data = home.join("data/computer-link");

    // Default state: approval off, no files created by reading `cl trust`.
    let out = cli(home, BIN).args(["trust"]).output().unwrap();
    assert_success(out.clone());
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("Per-device approval: off"), "{stdout}");
    assert!(
        !data.join("host.json").exists(),
        "cl trust list should not create host.json"
    );

    // Enable per-device approval and verify defaults stay off.
    assert_success(
        cli(home, BIN)
            .args(["trust", "require", "on"])
            .output()
            .unwrap(),
    );
    let host_json: serde_json::Value =
        serde_json::from_slice(&fs::read(data.join("host.json")).unwrap()).unwrap();
    assert_eq!(host_json["require_device_approval"], true);
    assert_eq!(host_json["autostart"], false);
    assert_eq!(host_json["clipboard_sync"], false);
    assert_eq!(host_json["power_agent"], false);
    assert_eq!(host_json["auto_update"], false);

    // Seed a pending approval entry, approve it, then revoke it via CLI.
    fs::write(
        data.join("trusted-devices.json"),
        r#"{"approved":[],"pending":[{"node_id":"n-test1","device_name":"laptop","login":"alice@example.com","last_seen":1}]}"#,
    )
    .unwrap();
    assert_success(
        cli(home, BIN)
            .args(["trust", "approve", "laptop"])
            .output()
            .unwrap(),
    );
    let list = cli(home, BIN).args(["trust", "list"]).output().unwrap();
    assert_success(list.clone());
    let stdout = String::from_utf8(list.stdout).unwrap();
    assert!(stdout.contains("Per-device approval: required"), "{stdout}");
    assert!(stdout.contains("Pending approval: none"), "{stdout}");
    assert!(stdout.contains("laptop  [n-test1]"), "{stdout}");

    assert_success(
        cli(home, BIN)
            .args(["trust", "revoke", "n-test1"])
            .output()
            .unwrap(),
    );
    let list = cli(home, BIN).args(["trust", "list"]).output().unwrap();
    assert_success(list.clone());
    let stdout = String::from_utf8(list.stdout).unwrap();
    assert!(stdout.contains("Approved devices: none"), "{stdout}");
}

#[test]
fn mcp_terminal_accepts_input_and_retires_completed_jobs() {
    use serde_json::{Value, json};
    let home = tempfile::tempdir().unwrap();
    with_mcp(home.path(), |call| {
        let mut invoke = |name: &str, args: Value| {
            let reply = call(name, args);
            assert_eq!(reply["isError"], false, "{reply}");
            serde_json::from_str::<Value>(reply["content"][0]["text"].as_str().unwrap()).unwrap()
        };
        let job = invoke("cl_terminal", json!({"args":["--local"],"background":true}));
        let mut output = String::new();
        let mut result = invoke(
            "cl_job",
            json!({"id":job["id"],"stdin":"echo answer-$((6*7))\nexit\n"}),
        );
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            output.push_str(result["stdout"].as_str().unwrap());
            if result["running"] == false {
                break;
            }
            assert!(Instant::now() < deadline, "{output}");
            std::thread::sleep(Duration::from_millis(50));
            result = invoke("cl_job", job.clone());
        }
        assert_eq!(result["exit_code"], 0);
        assert!(output.contains("answer-42"), "{output}");
        assert_eq!(call("cl_job", job)["isError"], true);
    });
}

fn with_mcp(
    home: &Path,
    run: impl FnOnce(&mut dyn FnMut(&str, serde_json::Value) -> serde_json::Value),
) {
    use serde_json::{Value, json};
    use std::io::Write;
    let mut child = cli(home, BIN)
        .env("SHELL", "/bin/sh")
        .arg("mcp")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut call = |name: &str, arguments: Value| {
        let msg = json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":name,"arguments":arguments}});
        writeln!(stdin, "{msg}").unwrap();
        let mut line = String::new();
        stdout.read_line(&mut line).unwrap();
        serde_json::from_str::<Value>(&line).unwrap()["result"].clone()
    };
    run(&mut call);
    drop(stdin);
    assert!(child.wait().unwrap().success());
}

#[test]
fn cli_and_mcp_share_preferences_and_validate_before_writing() {
    use serde_json::{Value, json};
    let home = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        let output = cli(home.path(), BIN).args(args).output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<Value>(&output.stdout).unwrap()
    };
    with_mcp(home.path(), |call| {
        let set = call("cl_settings", json!({"args":["--clipboard-sync","true"]}));
        assert_eq!(set["isError"], false, "{set}");
        assert_eq!(run(&["settings"])["clipboard_sync"], true);
        let invalid = call(
            "cl_settings",
            json!({"args":["--clipboard-sync","false","--port","0"]}),
        );
        assert_eq!(invalid["isError"], true);
        assert_eq!(run(&["settings"])["clipboard_sync"], true);
        let saved = run(&["routes", "office", "lan"]);
        let read = call("cl_routes", json!({"args":["office"]}));
        let reply: Value =
            serde_json::from_str(read["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(reply["stdout"].as_str().unwrap()).unwrap(),
            saved
        );
        let invalid = call(
            "cl_clipboard",
            json!({"args":["get"],"stdin":"never-log-this-value"}),
        );
        assert_eq!(invalid["isError"], true);
        assert_eq!(
            call("cl_host", json!({"args":["--managed"]}))["isError"],
            true
        );
        assert_eq!(
            call("cl_computer_use", json!({"args":["allow","--all","--yes"]}))["isError"],
            true
        );
    });
    let log =
        fs::read_to_string(home.path().join("data/computer-link/mcp-commands.jsonl")).unwrap();
    assert!(!log.contains("never-log-this-value"));
}

#[test]
fn schedule_preserves_other_entries_and_rejects_unknown_ids() {
    let home = tempfile::tempdir().unwrap();
    let schedule = |args: &[&str]| {
        cli(home.path(), BIN)
            .arg("schedule")
            .args(args)
            .output()
            .unwrap()
    };
    let folder = home.path().to_str().unwrap();
    assert_success(schedule(&["add", "one", folder]));
    assert_success(schedule(&["add", "two", folder, "--every", "week"]));
    assert_success(schedule(&["every", "1", "hour"]));
    assert!(!schedule(&["remove", "99"]).status.success());
    assert_success(schedule(&["remove", "1"]));
    let list: serde_json::Value = serde_json::from_slice(&schedule(&["list"]).stdout).unwrap();
    assert_eq!(list.as_array().unwrap().len(), 1);
    assert_eq!(list[0]["device"], "two");
    assert_eq!(list[0]["every"], "Week");
}
