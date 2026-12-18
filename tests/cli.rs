use std::process::Command;

#[test]
fn command_failure_prints_error_even_when_logging_is_off() {
    let output = Command::new(env!("CARGO_BIN_EXE_computer-link"))
        .args(["get", "example-device", "report.pdf", "--limit=-1"])
        .env("RUST_LOG", "off")
        .env("COMPUTER_LINK_NO_HISTORY", "1")
        .output()
        .unwrap();

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "{stderr}");
    assert!(output.stdout.is_empty());
    assert!(
        stderr.contains("ERROR] speed limit must be a non-negative number of MB/s"),
        "missing fatal error in stderr: {stderr:?}"
    );
}
