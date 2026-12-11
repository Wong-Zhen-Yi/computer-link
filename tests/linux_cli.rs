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
        // `cl config` registers Computer Link with Claude Code and Codex. Keep both
        // in the temporary home.
        .env_remove("CLAUDE_CONFIG_DIR")
        .env_remove("CODEX_HOME")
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
    output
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
    assert_eq!(
        command["inputSchema"]["required"],
        serde_json::json!(["device", "command"])
    );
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
    assert_eq!(all.lines().count(), 5, "{all}");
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
    // Hosting at sign-in off, so setup doesn't try to start a host.
    fs::create_dir_all(&data).unwrap();
    fs::write(data.join("host.json"), br#"{"autostart":false}"#).unwrap();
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
fn config_registers_and_uninstall_removes_the_chrome_companion() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    fs::set_permissions(home, fs::Permissions::from_mode(0o700)).unwrap();
    let chrome = home.join("chrome");
    fs::create_dir_all(&chrome).unwrap();
    let dir = chrome.to_str().unwrap();
    let manifest = chrome.join("NativeMessagingHosts/com.computer_link.companion.json");

    config(home, &["--chrome-user-data-dir", dir]);
    let registered: serde_json::Value =
        serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    let wrapper = fs::read_to_string(registered["path"].as_str().unwrap()).unwrap();
    let installed = home.join("data/computer-link/bin/computer-link");
    assert!(wrapper.contains(installed.to_str().unwrap()), "{wrapper}");
    let rerun = config(home, &["--check", "--chrome-user-data-dir", dir]);
    assert!(String::from_utf8_lossy(&rerun.stdout).contains("[ ok ] Chrome companion"));

    assert_success(
        cli(home, BIN)
            .args(["uninstall", "--chrome-user-data-dir", dir])
            .output()
            .unwrap(),
    );
    assert!(!manifest.exists());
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

fn wait_until(mut done: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(20);
    while Instant::now() < deadline {
        if done() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    false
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
}

/// A `cl` whose one other computer, `pc`, is a folder here: a stand-in
/// `tailscale` lists it, and a stand-in `ssh` runs commands in `<home>/pc`.
/// Only debug builds take the stand-in `tailscale`.
#[cfg(debug_assertions)]
struct FakeTailnet(tempfile::TempDir);

#[cfg(debug_assertions)]
impl FakeTailnet {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        fs::set_permissions(home.path(), fs::Permissions::from_mode(0o700)).unwrap();
        fs::create_dir(home.path().join("bin")).unwrap();
        fs::create_dir(home.path().join("pc")).unwrap();
        let fake = Self(home);
        fake.program(
            "tailscale",
            r#"echo '{"BackendState":"Running","Self":{"UserID":7,"TailscaleIPs":["100.64.0.1"]},
            "Peer":{"a":{"ID":"n1","UserID":7,"HostName":"pc","DNSName":"pc.x.ts.net.","OS":"linux","Online":false,"TailscaleIPs":["100.64.0.2"]}}}'"#,
        );
        fake.program(
            "ssh",
            r#"for last; do :; done
            cd "$HOME/pc" && HOME=$HOME/pc XDG_DATA_HOME= SHELL=/bin/sh exec sh -c "$last""#,
        );
        fake
    }

    fn program(&self, name: &str, script: &str) {
        let path = self.0.path().join("bin").join(name);
        fs::write(&path, format!("#!/bin/sh\n{script}\n")).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = cli(self.0.path(), BIN);
        let path = std::env::var("PATH").unwrap();
        command
            .env("PATH", format!("{}/bin:{path}", self.0.path().display()))
            .env(
                "COMPUTER_LINK_TEST_TAILSCALE",
                self.0.path().join("bin/tailscale"),
            )
            .stdin(Stdio::null())
            .args(args);
        command
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    /// Standard output of a command that must work.
    fn out(&self, args: &[&str]) -> String {
        let output = self.run(args);
        assert!(output.status.success(), "{args:?}: {output:?}");
        String::from_utf8(output.stdout).unwrap()
    }

    fn json(&self, args: &[&str]) -> serde_json::Value {
        serde_json::from_str(&self.out(args)).unwrap()
    }
}

#[cfg(debug_assertions)]
#[test]
fn devices_list_capabilities_and_leave_unknown_ones_null() {
    let net = FakeTailnet::new();
    let data = net.0.path().join("data/computer-link");
    fs::create_dir_all(&data).unwrap();
    fs::write(
        data.join("app.ron"),
        r#"{"wake_settings":"{\"n1\":{\"mac\":\"00:11:22:33:44:55\",\"relay\":\"\",\"port\":1}}"}"#,
    )
    .unwrap();
    let list = net.json(&["devices", "--json"]);
    let device = &list["devices"][0];
    assert_eq!(device["name"], "pc");
    assert_eq!(device["computer_link"], "offline");
    let can = &device["capabilities"];
    assert_eq!(can["os"], "linux");
    assert_eq!(can["online"], false);
    assert_eq!(can["hosting"], false);
    assert_eq!(can["can_wake"], true);
    assert!(can["cores"].is_null() && can["nvenc"].is_null());
}

#[cfg(debug_assertions)]
#[test]
fn jobs_outlive_the_command_that_starts_them() {
    let net = FakeTailnet::new();
    let id = net.out(&[
        "job",
        "start",
        "pc",
        "--",
        "echo begun;",
        "sleep 2;",
        "exit 3",
    ]);
    let id = id.trim();
    assert_eq!(
        net.json(&["job", "status", id, "--json"])["state"],
        "running"
    );
    assert!(wait_until(|| {
        net.json(&["job", "status", id, "--json"])["state"] == "finished"
    }));
    assert_eq!(net.out(&["job", "logs", id, "--tail", "5"]), "begun\n");

    // Deleting needs a look or a yes before anything is contacted.
    let deleting = net.run(&["job", "pull", id, "--delete"]);
    assert!(!deleting.status.success());
    assert!(String::from_utf8_lossy(&deleting.stderr).contains("--dry-run"));

    // Its end is remembered, so the other computer isn't asked again.
    net.program("ssh", "exit 255");
    let job = net.json(&["job", "status", id, "--json"]);
    assert_eq!(job["exit_code"], 3);
    assert!(job["ended_at"].as_i64() > job["started_at"].as_i64());
    assert_eq!(net.json(&["job", "list", "--json"])[0]["id"], id);

    let record = net
        .0
        .path()
        .join(format!("data/computer-link/jobs/{id}.json"));
    let mode = |path: &Path| fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&record), 0o600, "commands can hold secrets");
    assert_eq!(mode(record.parent().unwrap()), 0o700);
}

#[cfg(debug_assertions)]
#[test]
fn a_connection_that_hangs_is_tried_again() {
    let net = FakeTailnet::new();
    let id = net.out(&["job", "start", "pc", "--", "sleep 60"]);
    let id = id.trim();
    net.program(
        "ssh",
        r#"[ -e "$HOME/hung" ] || { touch "$HOME/hung"; exec sleep 60; }
        cd "$HOME/pc" && HOME=$HOME/pc XDG_DATA_HOME= SHELL=/bin/sh exec sh"#,
    );
    assert_eq!(
        net.json(&["job", "status", id, "--json"])["state"],
        "running"
    );
    net.out(&["job", "stop", id]);
}

#[cfg(debug_assertions)]
#[test]
fn a_job_whose_start_got_no_answer_can_still_be_found() {
    let net = FakeTailnet::new();
    // Refused by the script, so there is nothing to find.
    let refused = net.run(&["job", "start", "--cwd", "nowhere", "pc", "--", "true"]);
    assert!(!refused.status.success());
    assert!(String::from_utf8_lossy(&refused.stderr).contains("there is no folder"));
    assert_eq!(net.json(&["job", "list", "--json"]), serde_json::json!([]));

    // The connection drops once the job is running.
    net.program(
        "ssh",
        r#"cd "$HOME/pc" && HOME=$HOME/pc XDG_DATA_HOME= SHELL=/bin/sh sh >/dev/null; exit 255"#,
    );
    let dropped = net.run(&["job", "start", "pc", "--", "sleep 60"]);
    assert!(!dropped.status.success());
    assert!(String::from_utf8_lossy(&dropped.stderr).contains("may or may not have started"));
    let job = net.json(&["job", "list", "--json"])[0].clone();
    assert_eq!(job["state"], "starting");

    net.program(
        "ssh",
        r#"cd "$HOME/pc" && HOME=$HOME/pc XDG_DATA_HOME= SHELL=/bin/sh exec sh"#,
    );
    let stopped = net.out(&["job", "stop", job["id"].as_str().unwrap()]);
    assert!(stopped.contains("stopped"), "{stopped}");
}

#[cfg(debug_assertions)]
#[test]
fn agents_keep_to_the_users_policy() {
    use std::io::Write;
    let net = FakeTailnet::new();
    let call = |name: &str, arguments: serde_json::Value| -> (bool, String) {
        let mut child = net
            .command(&["mcp"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let request = serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": name, "arguments": arguments },
        });
        writeln!(stdin, "{request}").unwrap();
        // Closing standard input would end the server before it answers.
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        drop(stdin);
        child.wait().unwrap();
        let reply: serde_json::Value = serde_json::from_str(&line).unwrap();
        (
            reply["result"]["isError"] == false,
            reply["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .to_owned(),
        )
    };
    let run = serde_json::json!({ "device": "pc", "command": "echo reboot" });
    let job = |cwd: &str| serde_json::json!({ "device": "pc", "command": "true", "cwd": cwd });
    fs::create_dir_all(net.0.path().join("pc/work/a")).unwrap();

    // Without a policy, anything goes.
    assert!(call("run_command", run.clone()).0);
    assert!(call("start_job", job("~")).0);

    let data = net.0.path().join("data/computer-link");
    let policy = |text: &str| fs::write(data.join("agent-policy.json"), text).unwrap();
    policy(r#"{"devices":{"pc":{"confirm":["restart","delete"]}}}"#);
    let (ran, why) = call("run_command", run.clone());
    assert!(!ran && why.contains("confirmation"), "{why}");
    let mut agreed = run.clone();
    agreed["confirm"] = true.into();
    assert!(call("run_command", agreed).0);
    // The other names of the same computer are no way around it.
    let mut by_ip = run.clone();
    by_ip["device"] = "100.64.0.2".into();
    assert!(!call("run_command", by_ip).0);
    let mut sync = serde_json::json!({
        "device": "pc", "local": net.0.path(), "remote": "~/work", "delete": true,
    });
    assert!(call("sync_folder", sync.clone()).1.contains("confirmation"));
    sync["dry_run"] = true.into();
    assert!(!call("sync_folder", sync).1.contains("confirmation"));

    policy(r#"{"devices":{"*":{"folders":["~/work"]}}}"#);
    assert!(call("start_job", job("work/a")).0);
    assert!(call("start_job", job("~")).1.contains("~/work"));
    assert!(call("run_command", run.clone()).1.contains("start_job"));
    for (tool, arguments) in [
        (
            "get_files",
            serde_json::json!({ "device": "pc", "paths": [".ssh/id"] }),
        ),
        (
            "send_files",
            serde_json::json!({ "device": "pc", "paths": [BIN] }),
        ),
        (
            "sync_folder",
            serde_json::json!({ "device": "pc", "local": "/tmp", "remote": "~" }),
        ),
        (
            "launch_app",
            serde_json::json!({ "device": "pc", "program": "xcalc" }),
        ),
    ] {
        let (ran, why) = call(tool, arguments);
        assert!(!ran && why.contains("policy"), "{tool}: {why}");
    }

    // A policy with a mistake stops everything instead of nothing.
    policy(r#"{"devices":{"pc":{"folder":["~/work"]}}}"#);
    assert!(
        call("start_job", job("~/work"))
            .1
            .contains("agent-policy.json")
    );
}

#[cfg(debug_assertions)]
#[test]
fn forwards_open_one_port_and_only_on_this_computer() {
    let net = FakeTailnet::new();
    let home = net.0.path();
    // Notes how it was called, and listens as ssh would.
    net.program(
        "ssh",
        r#"case " $* " in *" -G "*) cat "$HOME/config" 2>/dev/null; exit 0;; esac
        echo "$@" >"$HOME/called"; exec sleep 60"#,
    );
    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let taken = server.local_addr().unwrap().port().to_string();
    let run = |args: &[&str]| {
        let output = net.run(args);
        assert!(!output.status.success());
        String::from_utf8(output.stderr).unwrap()
    };
    // A port in use here, and a computer that isn't yours.
    let why = run(&["forward", "pc", "8080", &taken]);
    assert!(why.contains("in use"), "{why}");
    let why = run(&["forward", "192.168.1.9", "8080"]);
    assert!(why.contains("no owned Tailscale computer"), "{why}");
    drop(server);

    // Ports from the SSH configuration would be opened along with it.
    fs::write(
        home.join("config"),
        "port 22\nlocalforward 9000 [db]:5432\n",
    )
    .unwrap();
    let why = run(&["forward", "pc", "8080", &taken]);
    assert!(why.contains("localforward"), "{why}");
    fs::remove_file(home.join("config")).unwrap();
    assert!(!home.join("called").exists());

    let mut child = net
        .command(&["forward", "pc", "8080", &taken])
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    assert!(wait_until(|| {
        fs::read_to_string(home.join("called")).is_ok_and(|args| args.ends_with('\n'))
    }));
    let called = fs::read_to_string(home.join("called")).unwrap();
    let _ = child.kill();
    let _ = child.wait();
    let only = format!(
        "-N -oExitOnForwardFailure=yes -oServerAliveInterval=15 \
                        -oServerAliveCountMax=3 -oGatewayPorts=no \
                        -L 127.0.0.1:{taken}:127.0.0.1:8080 -- 100.64.0.2"
    );
    assert!(called.trim_end().ends_with(&only), "{called}");
    assert!(called.contains("StrictHostKeyChecking=yes"), "{called}");
}

/// A `cl mcp` that stays open between calls, as an agent keeps it.
#[cfg(debug_assertions)]
struct Agent {
    child: Child,
    stdin: Option<std::process::ChildStdin>,
    stdout: BufReader<std::process::ChildStdout>,
}

#[cfg(debug_assertions)]
impl Agent {
    fn new(net: &FakeTailnet) -> Self {
        let mut child = net
            .command(&["mcp"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Self {
            child,
            stdin,
            stdout,
        }
    }

    /// Whether the tool worked, and what it said.
    fn call(&mut self, name: &str, arguments: serde_json::Value) -> (bool, String) {
        use std::io::Write;
        let request = serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": name, "arguments": arguments },
        });
        writeln!(self.stdin.as_mut().unwrap(), "{request}").unwrap();
        let mut line = String::new();
        self.stdout.read_line(&mut line).unwrap();
        let reply: serde_json::Value = serde_json::from_str(&line).unwrap();
        (
            reply["result"]["isError"] == false,
            reply["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .to_owned(),
        )
    }
}

#[cfg(debug_assertions)]
impl Drop for Agent {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(debug_assertions)]
#[test]
fn power_actions_always_need_the_users_word() {
    let net = FakeTailnet::new();
    let mut agent = Agent::new(&net);
    for action in ["sleep", "restart", "shutdown"] {
        let arguments = serde_json::json!({ "device": "pc", "action": action });
        let (done, why) = agent.call("power_device", arguments);
        assert!(!done && why.contains("confirm"), "{why}");
    }
    // Waking ends nothing, but needs to have been set up.
    let wake = |device: &str| serde_json::json!({ "device": device, "action": "wake" });
    let (done, why) = agent.call("power_device", wake("pc"));
    assert!(!done && why.contains("MAC address"), "{why}");
    let (done, why) = agent.call("power_device", wake("192.168.1.9"));
    assert!(!done && why.contains("no owned"), "{why}");
}

#[cfg(debug_assertions)]
#[test]
fn an_agents_forwards_close_when_stopped_or_when_it_leaves() {
    let net = FakeTailnet::new();
    // Listens as ssh would, or fails as it would.
    net.program(
        "ssh",
        r#"case " $* " in *" -G "*) exit 0;; esac
        [ -e "$HOME/broken" ] && { echo "pc: no route" >&2; exit 255; }
        for word; do case $word in 127.0.0.1:*) to=${word#*:}; break;; esac; done
        exec python3 -c "import socket,time;s=socket.create_server(('127.0.0.1',${to%%:*}));time.sleep(60)""#,
    );
    let free = || {
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        server.local_addr().unwrap().port()
    };
    let (port, other) = (free(), free());
    let answers = |port: u16| std::net::TcpStream::connect(("127.0.0.1", port)).is_ok();
    let start =
        |port: u16| serde_json::json!({ "device": "pc", "remote_port": 80, "local_port": port });
    let mut agent = Agent::new(&net);

    let (ok, text) = agent.call("start_forward", start(port));
    assert!(ok && text.contains(&format!("127.0.0.1:{port}")), "{text}");
    assert!(answers(port));
    // The thread that started it is long gone.
    std::thread::sleep(Duration::from_millis(500));
    assert!(answers(port));
    let (ok, text) = agent.call("start_forward", start(port));
    assert!(!ok && text.contains("in use"), "{text}");
    let list = agent.call("list_forwards", serde_json::json!({})).1;
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&list)
            .unwrap()
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let stop = serde_json::json!({ "local_port": port });
    assert!(agent.call("stop_forward", stop.clone()).0);
    assert!(wait_until(|| !answers(port)));
    assert!(!agent.call("stop_forward", stop).0);

    // One that can't open says why and leaves nothing behind.
    fs::write(net.0.path().join("broken"), "").unwrap();
    let (ok, text) = agent.call("start_forward", start(other));
    assert!(!ok && text.contains("no route"), "{text}");
    assert_eq!(agent.call("list_forwards", serde_json::json!({})).1, "[]");
    fs::remove_file(net.0.path().join("broken")).unwrap();

    assert!(agent.call("start_forward", start(other)).0);
    agent.stdin = None;
    assert!(agent.child.wait().unwrap().success());
    assert!(wait_until(|| !answers(other)));

    // A limit on folders is a limit on this too.
    fs::write(
        net.0.path().join("data/computer-link/agent-policy.json"),
        r#"{"devices":{"pc":{"folders":["~/work"]}}}"#,
    )
    .unwrap();
    let (ok, text) = Agent::new(&net).call("start_forward", start(other));
    assert!(!ok && text.contains("policy"), "{text}");
}
