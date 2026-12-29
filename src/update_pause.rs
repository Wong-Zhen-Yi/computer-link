//! Windows updater builds can wait between compiler invocations. The gate is
//! scoped to one Cargo invocation and vanishes when its owner closes it.

use std::env;
use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::os::windows::{fs::OpenOptionsExt, process::CommandExt};
use std::path::Path;
use std::process::{self, Command};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_DELETE_ON_CLOSE;

const GATE: &str = "COMPUTER_LINK_UPDATE_GATE";
const MAX_WAIT: Duration = Duration::from_secs(900);

/// Leave custom compilers and wrappers alone, including those in Cargo's
/// directory hierarchy. Skip configs with includes we can't inspect here.
fn custom_config(dir: &Path) -> bool {
    ["config.toml", "config"]
        .iter()
        .any(|file| match fs::read_to_string(dir.join(file)) {
            Ok(text) => {
                let text = text.to_ascii_lowercase();
                text.contains("rustc") || text.contains("include")
            }
            Err(e) => e.kind() != io::ErrorKind::NotFound,
        })
}

fn new_gate(dir: &Path) -> io::Result<tempfile::NamedTempFile> {
    let mut gate = tempfile::Builder::new()
        .prefix(&format!("update-build-{}-", process::id()))
        .rand_bytes(20)
        .suffix(".gate")
        .make_in(dir, |path| {
            File::options()
                .create_new(true)
                .write(true)
                .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
                .open(path)
        })?;
    gate.write_all(&0u64.to_le_bytes())?;
    Ok(gate)
}

/// Hold the returned handle until Cargo exits. Failure to set up optional
/// pause support must never prevent the update.
pub(super) fn attach(command: &mut Command, src: &Path) -> Option<tempfile::NamedTempFile> {
    let home = env::var_os("CARGO_HOME")
        .map(|path| src.join(path))
        .or_else(|| env::home_dir().map(|dir| dir.join(".cargo")))?;
    if [
        "RUSTC",
        "RUSTC_WRAPPER",
        "RUSTC_WORKSPACE_WRAPPER",
        "CARGO_BUILD_RUSTC",
        "CARGO_BUILD_RUSTC_WRAPPER",
        "CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER",
    ]
    .iter()
    .any(|key| env::var_os(key).is_some())
        || custom_config(&home)
        || src
            .ancestors()
            .any(|dir| custom_config(&dir.join(".cargo")))
    {
        return None;
    }
    let wrapper = env::current_exe().ok()?;
    let gate = new_gate(&crate::settings::data_dir().ok()?).ok()?;
    command.env("RUSTC_WRAPPER", wrapper).env(GATE, gate.path());
    Some(gate)
}

fn waiting(path: &Path, now: u64) -> bool {
    let mut bytes = [0; 8];
    if File::open(path)
        .and_then(|mut f| f.read_exact(&mut bytes))
        .is_err()
    {
        return false;
    }
    let remaining = u64::from_le_bytes(bytes).saturating_sub(now);
    (1..=MAX_WAIT.as_secs()).contains(&remaining)
}

/// Cargo invokes RUSTC_WRAPPER with the compiler as its first argument.
pub(super) fn run_if_wrapper() {
    let Some(path) = env::var_os(GATE) else {
        return;
    };
    let mut args = env::args_os().skip(1);
    let Some(compiler) = args.next() else { return };
    if Path::new(&compiler).file_stem() != Some("rustc".as_ref()) {
        return;
    }
    let start = Instant::now();
    while start.elapsed() < MAX_WAIT {
        let Ok(now) = SystemTime::now().duration_since(UNIX_EPOCH) else {
            break;
        };
        if !waiting(Path::new(&path), now.as_secs()) {
            break;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    let status = Command::new(compiler)
        .args(args)
        .env_remove(GATE)
        .env_remove("RUSTC_WRAPPER")
        .creation_flags(crate::CREATE_NO_WINDOW)
        .status();
    match status {
        Ok(status) => process::exit(status.code().unwrap_or(1)),
        Err(error) => {
            eprintln!("Could not start rustc: {error}");
            process::exit(1);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Seek;

    #[test]
    fn pause_expires_resumes_and_cannot_leak_into_another_build() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut first = new_gate(dir.path())?;
        let second = new_gate(dir.path())?;
        let path = first.path().to_owned();
        assert!(!waiting(&path, 100));
        first.rewind()?;
        first.write_all(&150u64.to_le_bytes())?;
        assert!(waiting(&path, 100));
        assert!(!waiting(&path, 150));
        assert!(!waiting(second.path(), 100));
        first.rewind()?;
        first.write_all(&0u64.to_le_bytes())?;
        assert!(!waiting(&path, 100));
        first.rewind()?;
        first.write_all(&u64::MAX.to_le_bytes())?;
        assert!(!waiting(&path, 100));
        drop(first);
        assert!(!path.exists());
        Ok(())
    }

    #[test]
    fn leaves_existing_wrappers_and_included_configs_alone() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("config.toml");
        fs::write(&path, "[build]\njobs = 2")?;
        assert!(!custom_config(dir.path()));
        fs::write(&path, "[build]\nrustc-wrapper = 'cache'")?;
        assert!(custom_config(dir.path()));
        fs::write(&path, "include = 'custom.toml'")?;
        assert!(custom_config(dir.path()));
        Ok(())
    }
}
