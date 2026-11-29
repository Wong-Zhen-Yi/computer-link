//! Makes the `ord` terminal commands available when the launcher opens, so
//! double-clicking ORD is enough to use `ord connect`, `ord devices` and the
//! rest from a new terminal. Each step changes only per-user files and does
//! nothing once the command is set up.
//!
//! - Linux: installs the per-user copy if there is none and links
//!   `~/.local/bin/ord` to it, as `ord config` does.
//! - Windows: adds the folder holding `ord.exe` to the user Path.
//! - macOS and other Unix systems: links `~/.local/bin/ord` to this program
//!   and adds `~/.local/bin` to the login shell's profile.

use anyhow::Result;

/// Sets up the terminal command in the background and logs what changed.
pub fn ensure_in_background() {
    let spawned = std::thread::Builder::new()
        .name("terminal command".into())
        .spawn(|| match ensure() {
            Ok(Some(done)) => log::info!("{done}"),
            Ok(None) => {}
            Err(e) => log::warn!("could not add the ord terminal command: {e:#}"),
        });
    if let Err(e) = spawned {
        log::warn!("could not add the ord terminal command: {e}");
    }
}

/// Returns a message for the user when something was set up.
#[cfg(target_os = "linux")]
fn ensure() -> Result<Option<String>> {
    let Some(link) = crate::hosting::add_terminal_command()? else {
        return Ok(None);
    };
    let on_path = std::env::var_os("PATH").is_some_and(|path| {
        std::env::split_paths(&path).any(|dir| Some(dir.as_path()) == link.parent())
    });
    Ok(Some(if on_path {
        format!(
            "Added the ord terminal command at {}. Open a new terminal to use it",
            link.display()
        )
    } else {
        format!(
            "Added the ord terminal command at {}. If a new terminal can't find it, \
             sign out and back in, or add $HOME/.local/bin to your PATH",
            link.display()
        )
    }))
}

#[cfg(windows)]
fn ensure() -> Result<Option<String>> {
    use anyhow::Context;
    let exe = std::env::current_exe()?;
    let dir = exe
        .parent()
        .context("cannot find the folder holding ord.exe")?;
    Ok(crate::config::add_to_path(dir)?.then(|| {
        format!(
            "Added {} to your Windows Path. Open a new terminal to run ord",
            dir.display()
        )
    }))
}

#[cfg(all(unix, not(target_os = "linux")))]
fn ensure() -> Result<Option<String>> {
    use std::fs;
    use std::os::unix::fs::symlink;

    use anyhow::Context;

    let home = std::env::home_dir().context("could not find your home directory")?;
    let bin = home.join(".local/bin");
    let link = bin.join("ord");
    let exe = fs::canonicalize(std::env::current_exe()?)?;
    let mut added = None;
    match fs::symlink_metadata(&link) {
        Ok(meta) if meta.file_type().is_symlink() => {
            // Follow ORD when it moves, but leave a link to another
            // existing program alone.
            if fs::canonicalize(&link).is_err() {
                fs::remove_file(&link)?;
                symlink(&exe, &link)?;
                added = Some(link.clone());
            }
        }
        Ok(_) => {
            log::warn!(
                "{} belongs to another program, so run ORD as {}",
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
            "Added the ord terminal command at {}. Open a new terminal to use it",
            link.display()
        )),
        (None, true) => Some(format!(
            "Added ~/.local/bin to your PATH in {}. Open a new terminal to use ord",
            profile.display()
        )),
    })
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
        "{separator}\n# Added by Open Remote Desktop for the ord terminal command.\nexport PATH=\"$HOME/.local/bin:$PATH\"\n"
    )?;
    Ok(true)
}

#[cfg(not(any(unix, windows)))]
fn ensure() -> Result<Option<String>> {
    Ok(None)
}
