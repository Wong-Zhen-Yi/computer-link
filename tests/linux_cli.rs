#![cfg(target_os = "linux")]

use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

const ORD: &str = env!("CARGO_BIN_EXE_ord");

fn cli(home: &Path, program: &str) -> Command {
    let mut command = Command::new(program);
    command
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join("config"))
        .env("XDG_DATA_HOME", home.join("data"))
        .env("XDG_RUNTIME_DIR", home)
        .env("RUST_LOG", "ord=info")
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

/// Runs `ord config` without a terminal, so it changes only ORD's own files.
fn config(home: &Path, args: &[&str]) -> Output {
    let output = cli(home, ORD).arg("config").args(args).output().unwrap();
    println!("{}", String::from_utf8_lossy(&output.stdout));
    output
}

#[test]
fn config_installs_a_stable_terminal_command() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    fs::set_permissions(home, fs::Permissions::from_mode(0o700)).unwrap();
    let link = home.join(".local/bin/ord");
    let installed = home.join("data/open-remote-desktop/bin/ord");
    fs::create_dir_all(link.parent().unwrap()).unwrap();
    symlink(ORD, &link).unwrap();

    let check = config(home, &["--check"]);
    assert!(
        !check.status.success(),
        "a missing install should fail the check"
    );
    assert!(String::from_utf8_lossy(&check.stdout).contains("ORD install"));
    assert!(!installed.exists(), "--check must not install");

    config(home, &[]);
    assert_eq!(fs::read_link(&link).unwrap(), installed);
    let rerun = config(home, &["--check"]);
    assert!(String::from_utf8_lossy(&rerun.stdout).contains(&format!(
        "[ ok ] ORD install        {}",
        installed.display()
    )));
    let path = std::env::join_paths([link.parent().unwrap(), Path::new("/usr/bin")]).unwrap();
    assert_success(
        cli(home, "sh")
            .env("PATH", path)
            .args(["-c", "ord --version"])
            .output()
            .unwrap(),
    );
    assert_success(cli(home, ORD).arg("uninstall").output().unwrap());
    assert!(link.symlink_metadata().is_err());
    assert!(!installed.exists());

    fs::write(&link, b"another program").unwrap();
    config(home, &[]);
    assert!(installed.exists());
    assert_success(cli(home, ORD).arg("uninstall").output().unwrap());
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
    let manifest = chrome.join("NativeMessagingHosts/com.open_remote_desktop.ord.json");

    config(home, &["--chrome-user-data-dir", dir]);
    let registered: serde_json::Value =
        serde_json::from_slice(&fs::read(&manifest).unwrap()).unwrap();
    let wrapper = fs::read_to_string(registered["path"].as_str().unwrap()).unwrap();
    let installed = home.join("data/open-remote-desktop/bin/ord");
    assert!(wrapper.contains(installed.to_str().unwrap()), "{wrapper}");
    let rerun = config(home, &["--check", "--chrome-user-data-dir", dir]);
    assert!(String::from_utf8_lossy(&rerun.stdout).contains("[ ok ] Chrome companion"));

    assert_success(
        cli(home, ORD)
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
    let bare = cli(home, ORD).output().unwrap();
    assert!(String::from_utf8_lossy(&bare.stdout).contains("Usage: ord"));
    assert_success(bare);

    for args in [
        vec!["gui"],
        vec!["restart"],
        vec!["connect", "unknown-device"],
    ] {
        let output = cli(home, ORD).args(args).output().unwrap();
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
    let data = home.join("data/open-remote-desktop");
    let gui = |args: &[&str]| {
        let mut command = cli(home, ORD);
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

    // Ask the detached launcher to close, the same way `ord restart` does.
    let restart = lock_file(&data.join("launcher-restart.lock"));
    restart.lock().unwrap();
    assert!(
        wait_until(|| !instance_held()),
        "the new launcher ignored the restart request"
    );
}
