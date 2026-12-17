//! Makes the `cl` terminal command available when the launcher opens, so
//! double-clicking Computer Link is enough to use `cl connect`, `cl devices`
//! and the rest from a new terminal. The program itself stays
//! `computer-link` (`computer-link.exe`); `cl` runs it. Each step changes
//! only per-user files and does nothing once the command is set up.
//!
//! - Linux: installs the per-user copy if there is none and links
//!   `~/.local/bin/cl` to it, as `cl config` does.
//! - Windows: writes `cl.cmd` next to `computer-link.exe` and adds that
//!   folder to the user Path. It is a `.cmd`, not a `cl.exe`, so it never stands in for
//!   the Visual C++ compiler, which build tools look up as `cl.exe`.
//! - macOS and other Unix systems: links `~/.local/bin/cl` to this program
//!   and adds `~/.local/bin` to the login shell's profile.

use anyhow::Result;

/// Sets up the terminal command in the background and logs what changed.
#[allow(dead_code)]
pub fn ensure_in_background() {
    let spawned = std::thread::Builder::new()
        .name("terminal command".into())
        .spawn(|| match ensure() {
            Ok(Some(done)) => log::info!("{done}"),
            Ok(None) => {}
            Err(e) => log::warn!("could not add the cl terminal command: {e:#}"),
        });
    if let Err(e) = spawned {
        log::warn!("could not add the cl terminal command: {e}");
    }
}

/// Returns a message for the user when something was set up.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn ensure() -> Result<Option<String>> {
    let Some(link) = crate::hosting::add_terminal_command()? else {
        #[cfg(target_os = "macos")]
        if let Some(home) = std::env::home_dir()
            && let Some(profile) = ensure_unix_profile_path(&home)?
        {
            return Ok(Some(format!(
                "Added ~/.local/bin to your PATH in {}. Open a new terminal to use cl",
                profile.display()
            )));
        }
        return Ok(None);
    };
    #[cfg(target_os = "macos")]
    if let Some(home) = std::env::home_dir() {
        let _ = ensure_unix_profile_path(&home);
    }
    let on_path = std::env::var_os("PATH").is_some_and(|path| {
        std::env::split_paths(&path).any(|dir| Some(dir.as_path()) == link.parent())
    });
    Ok(Some(if on_path || cfg!(target_os = "macos") {
        format!(
            "Added the cl terminal command at {}. Open a new terminal to use it",
            link.display()
        )
    } else {
        format!(
            "Added the cl terminal command at {}. If a new terminal can't find it, \
             sign out and back in, or add $HOME/.local/bin to your PATH",
            link.display()
        )
    }))
}

#[cfg(windows)]
fn ensure() -> Result<Option<String>> {
    use anyhow::Context;
    let exe = crate::hosting::binary_path()?;
    let dir = exe
        .parent()
        .context("cannot find the folder holding computer-link.exe")?;
    let shim = write_shim(&exe)?;
    let path = crate::config::add_to_path(dir)?;
    Ok((shim || path).then(|| {
        format!(
            "Added the cl terminal command at {}. Open a new terminal to use it",
            dir.join("cl.cmd").display()
        )
    }))
}

/// The contents of `cl.cmd`: runs the `computer-link.exe` beside it with the same
/// arguments and passes back its exit code.
#[cfg(any(windows, test))]
fn shim_text(exe_name: &str) -> String {
    format!("@\"%~dp0{exe_name}\" %*\r\n")
}

/// Writes `cl.cmd` next to `exe` unless it is already there. Returns
/// whether it was written.
#[cfg(windows)]
pub(crate) fn write_shim(exe: &std::path::Path) -> Result<bool> {
    use anyhow::Context;
    let name = exe
        .file_name()
        .and_then(|n| n.to_str())
        .context("the program has no file name")?;
    let shim = exe.with_file_name(format!("{}.cmd", crate::COMMAND));
    let text = shim_text(name);
    if std::fs::read_to_string(&shim).is_ok_and(|current| current == text) {
        return Ok(false);
    }
    std::fs::write(&shim, text).with_context(|| format!("could not write {}", shim.display()))?;
    Ok(true)
}

#[cfg(all(unix, not(any(target_os = "linux", target_os = "macos"))))]
fn ensure() -> Result<Option<String>> {
    use std::fs;
    use std::os::unix::fs::symlink;

    use anyhow::Context;

    let home = std::env::home_dir().context("could not find your home directory")?;
    let bin = home.join(".local/bin");
    let link = bin.join(crate::COMMAND);
    let exe = fs::canonicalize(std::env::current_exe()?)?;
    let mut added = None;
    match fs::symlink_metadata(&link) {
        Ok(meta) if meta.file_type().is_symlink() => {
            // Follow Computer Link when it moves, but leave a link to another
            // existing program alone.
            if fs::canonicalize(&link).is_err() {
                fs::remove_file(&link)?;
                symlink(&exe, &link)?;
                added = Some(link.clone());
            }
        }
        Ok(_) => {
            log::warn!(
                "{} belongs to another program, so run Computer Link as {}",
                link.display(),
                exe.display()
            );
            return Ok(None);
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            fs::create_dir_all(&bin)?;
            symlink(&exe, &link)?;
            added = Some(link.clone());
        }
        Err(e) => return Err(e.into()),
    }
    let profile = profile_path(&home);
    let profile_changed = add_to_profile(&profile)?;
    Ok(match (added, profile_changed) {
        (None, false) => None,
        (Some(link), _) => Some(format!(
            "Added the cl terminal command at {}. Open a new terminal to use it",
            link.display()
        )),
        (None, true) => Some(format!(
            "Added ~/.local/bin to your PATH in {}. Open a new terminal to use cl",
            profile.display()
        )),
    })
}

/// Adds `~/.local/bin` to the login shell profile on Unix systems where it is
/// not on `PATH` by default (such as macOS). Returns the edited profile path.
#[cfg(all(unix, not(target_os = "linux")))]
pub(crate) fn ensure_unix_profile_path(
    home: &std::path::Path,
) -> Result<Option<std::path::PathBuf>> {
    let profile = profile_path(home);
    Ok(add_to_profile(&profile)?.then_some(profile))
}

/// The login profile of the user's shell.
#[cfg(all(unix, not(target_os = "linux")))]
fn profile_path(home: &std::path::Path) -> std::path::PathBuf {
    let shell = std::env::var("SHELL").unwrap_or_default();
    home.join(match shell.rsplit('/').next().unwrap_or_default() {
        "bash" => ".bash_profile",
        // zsh is the default shell on macOS.
        "zsh" => ".zprofile",
        "" if cfg!(target_os = "macos") => ".zprofile",
        _ => ".profile",
    })
}

/// Adds `~/.local/bin` to PATH in `profile` unless it is mentioned already.
/// Returns whether the profile changed.
#[cfg(all(unix, not(target_os = "linux")))]
fn add_to_profile(profile: &std::path::Path) -> Result<bool> {
    use std::io::Write;
    let current = match std::fs::read_to_string(profile) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.into()),
    };
    if current.contains(".local/bin") {
        return Ok(false);
    }
    let mut file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(profile)?;
    let separator = if current.is_empty() || current.ends_with('\n') {
        ""
    } else {
        "\n"
    };
    write!(
        file,
        "{separator}\n# Added by Computer Link for the cl terminal command.\nexport PATH=\"$HOME/.local/bin:$PATH\"\n"
    )?;
    Ok(true)
}

#[cfg(not(any(unix, windows)))]
fn ensure() -> Result<Option<String>> {
    Ok(None)
}

#[cfg(test)]
mod tests {
    #[test]
    fn shim_runs_the_program_beside_it() {
        assert_eq!(
            super::shim_text("computer-link.exe"),
            "@\"%~dp0computer-link.exe\" %*\r\n"
        );
    }
}
