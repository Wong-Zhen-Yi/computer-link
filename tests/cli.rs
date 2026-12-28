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

#[test]
fn render_worker_script_passes_its_own_tests() {
    let (python, args): (&str, &[&str]) = if cfg!(windows) {
        ("py", &["-3"])
    } else {
        ("python3", &[])
    };
    let script = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/scripts/render-offload/test_render_worker.py"
    );
    let output = match Command::new(python)
        .args(args)
        .args(["-B", script])
        .env("CL_TEST_POOL_BINARY", env!("CARGO_BIN_EXE_computer-link"))
        .env("COMPUTER_LINK_NO_HISTORY", "1")
        .output()
    {
        Ok(output) => output,
        Err(error) => {
            eprintln!("skipped: {python} did not start: {error}");
            return;
        }
    };
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}
