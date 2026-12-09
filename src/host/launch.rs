//! Start a program on the host's interactive desktop for a remote Launch request.

use std::path::{Component, Path};
use std::process::{Command, Stdio};

use anyhow::{Context, Result, bail, ensure};

const MAX_ARGS: usize = 64;
const MAX_LEN: usize = 4 * 1024;

/// Validates and starts `program` with `args` without waiting for it to exit.
pub(super) fn start(program: &str, args: &[String]) -> Result<()> {
    let program = validate_program(program)?;
    ensure!(
        args.len() <= MAX_ARGS,
        "too many arguments (max {MAX_ARGS})"
    );
    for arg in args {
        ensure!(!arg.contains('\0'), "arguments must not contain NUL bytes");
        ensure!(arg.len() <= MAX_LEN, "an argument is too long");
    }

    let mut command = Command::new(&program);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    crate::launcher::detach(&mut command);
    command
        .spawn()
        .with_context(|| format!("could not start {}", program.display()))?;
    Ok(())
}

fn validate_program(program: &str) -> Result<std::path::PathBuf> {
    ensure!(!program.is_empty(), "supply a program to launch");
    ensure!(
        !program.contains('\0') && program.len() <= MAX_LEN,
        "program path is invalid or too long"
    );
    let path = Path::new(program);
    // Refuse path traversal oddities in relative PATH names; absolute paths are fine.
    if !path_is_absolute_or_path_lookup(path) {
        bail!("program must be an absolute path or a PATH name without directories");
    }
    ensure!(
        path.components()
            .all(|c| !matches!(c, Component::ParentDir | Component::CurDir)),
        "program path must not contain . or .."
    );
    if !path.is_absolute() {
        ensure!(
            path.components().count() == 1,
            "program must be an absolute path or a PATH name without directories"
        );
        ensure!(
            path.file_name().is_some_and(|name| !name.is_empty()),
            "supply a program to launch"
        );
    }
    Ok(path.to_path_buf())
}

fn path_is_absolute_or_path_lookup(path: &Path) -> bool {
    path.is_absolute() || path.components().count() == 1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_empty_and_nul_program() {
        assert!(validate_program("").is_err());
        assert!(validate_program("a\0b").is_err());
        assert!(validate_program("foo/bar").is_err());
        assert!(validate_program("..").is_err());
        assert!(validate_program("xcalc").is_ok());
        #[cfg(unix)]
        assert!(validate_program("/usr/bin/xcalc").is_ok());
        #[cfg(windows)]
        assert!(validate_program(r"C:\Windows\System32\notepad.exe").is_ok());
    }
}
