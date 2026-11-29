#![cfg(target_os = "linux")]

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;
use std::process::{Command, Output};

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

#[test]
fn install_registers_a_stable_terminal_command() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    fs::set_permissions(home, fs::Permissions::from_mode(0o700)).unwrap();
    let link = home.join(".local/bin/ord");
    let installed = home.join("data/open-remote-desktop/bin/ord");
    fs::create_dir_all(link.parent().unwrap()).unwrap();
    symlink(ORD, &link).unwrap();

    assert_success(cli(home, ORD).arg("install").output().unwrap());
    assert_eq!(fs::read_link(&link).unwrap(), installed);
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
    assert_success(cli(home, ORD).arg("install").output().unwrap());
    assert_success(cli(home, ORD).arg("uninstall").output().unwrap());
    assert_eq!(fs::read(&link).unwrap(), b"another program");

    fs::remove_file(&link).unwrap();
    assert_success(cli(home, ORD).arg("install").output().unwrap());
    assert_eq!(fs::read_link(&link).unwrap(), installed);
}

#[test]
fn headless_terminal_shows_help_and_reports_gui_requirement() {
    let home = tempfile::tempdir().unwrap();
    let home = home.path();
    let bare = cli(home, ORD).output().unwrap();
    assert!(String::from_utf8_lossy(&bare.stdout).contains("Usage: ord"));
    assert_success(bare);

    for args in [vec!["gui"], vec!["connect", "unknown-device"]] {
        let output = cli(home, ORD).args(args).output().unwrap();
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("graphical session"));
    }
}
