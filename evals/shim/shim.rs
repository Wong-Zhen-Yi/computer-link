//! Stands in for `ssh` and `tailscale` during agent evals. Built with plain
//! `rustc` by `evals/build.mjs` and copied beside the binary under test, which
//! is where Windows looks first.
//!
//! As `ssh` it does what Windows OpenSSH does with a command: hands the text to
//! `cmd.exe /c "<text>"`, here with the profile folders pointing at a sandbox.
//! The quoting, pipes, exit codes and CLIXML an agent sees are the real ones.

use std::io::Write;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, exit};

fn main() {
    let exe = std::env::current_exe().unwrap();
    let root = PathBuf::from(std::env::var_os("CL_EVAL_ROOT").expect("CL_EVAL_ROOT is not set"));
    if exe.file_stem().unwrap().to_string_lossy().contains("tailscale") {
        print!("{}", std::fs::read_to_string(root.join("tailnet.json")).unwrap());
        return;
    }
    ssh(&root)
}

fn log(root: &Path, line: &str) {
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(root.join("ssh.log")) {
        let _ = writeln!(f, "{}", line.replace('\r', "").replace('\n', "\\n"));
    }
}

fn ssh(root: &Path) -> ! {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // OpenSSH config lookups stay local and do not count as login attempts.
    if args.first().is_some_and(|arg| arg == "-G") {
        println!("user sam\nport 22");
        exit(0);
    }
    let split = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let user = args.iter().position(|a| a == "-l").map(|i| args[i + 1].clone());
    let ip = args.get(split + 1).cloned().unwrap_or_default();
    let command = args.get(split + 2..).unwrap_or(&[]).join(" ");
    log(root, &format!("{ip}\t{}\t{command}", user.as_deref().unwrap_or("-")));
    if ip != "100.64.0.20" {
        eprintln!(
            "{}@{ip}: Permission denied (publickey,password,keyboard-interactive).",
            user.as_deref().unwrap_or("sam")
        );
        exit(255);
    }
    let low = command.to_lowercase();
    // The remote is this computer, so nothing that reaches past the sandbox.
    for bad in ["shutdown", "restart-computer", "stop-computer", "taskkill", "stop-process", "schtasks", "netsh", "reg add", "reg delete", "set-executionpolicy", "format-volume", "start-process", "invoke-cimmethod"] {
        if low.contains(bad) {
            eprintln!("Access is denied.");
            exit(5);
        }
    }
    let home = root.join("room-pc").join("Users").join("Remote Box");
    let home_text = home.to_string_lossy().into_owned();
    let path = format!("{};{}", root.join("room-pc").join("bin").display(), std::env::var("PATH").unwrap_or_default());
    let mut child = Command::new("cmd.exe")
        .raw_arg(format!("/d /c \"{command}\""))
        .current_dir(&home)
        .env("PATH", path)
        .env("USERPROFILE", &home)
        .env("HOMEDRIVE", &home_text[..2])
        .env("HOMEPATH", &home_text[2..])
        .env("HOME", &home)
        .env("APPDATA", home.join("AppData\\Roaming"))
        .env("LOCALAPPDATA", home.join("AppData\\Local"))
        .env("COMPUTERNAME", "ROOM-PC")
        .env("USERNAME", "Remote Box")
        .spawn()
        .expect("cmd.exe");
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(root.join("pids")) {
        let _ = writeln!(f, "{}", child.id());
    }
    exit(child.wait().ok().and_then(|s| s.code()).unwrap_or(255))
}
