//! Keeps the host's desktop on screen for the length of a desktop session.
//!
//! Some Linux screen lockers, light-locker with LightDM for one, lock by
//! switching the seat to a greeter on another virtual terminal. The X server of
//! the signed-in desktop keeps running in the background but stops drawing, so
//! capture produces black frames. A session brings the desktop forward through
//! logind and locks it again when the session ends.

/// Locks the desktop again when dropped, if starting the session unlocked it.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub struct Relock {
    #[cfg(target_os = "linux")]
    session: String,
}

/// Brings this desktop's login session to the front of its seat if another
/// session, such as a lock-screen greeter, has taken it over.
#[cfg(target_os = "linux")]
pub fn bring_forward() -> Option<Relock> {
    use std::time::{Duration, Instant};
    let session = std::env::var("XDG_SESSION_ID").ok()?;
    if active(&session) != Some(false) {
        return None;
    }
    log::info!(
        "desktop session {session} is not on screen (locked or switched away); bringing it forward"
    );
    // Unlock first: a locker that only sees the session come back switches
    // to its greeter again a few seconds later.
    if let Err(e) = loginctl(&["unlock-session", &session]) {
        log::warn!("could not unlock the desktop: {e:#}");
    }
    if let Err(e) = loginctl(&["activate", &session]) {
        log::warn!("could not bring the desktop forward: {e:#}");
        return None;
    }
    let deadline = Instant::now() + Duration::from_secs(2);
    while active(&session) != Some(true) {
        if Instant::now() > deadline {
            log::warn!("desktop session {session} is still not on screen");
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Some(Relock { session })
}

#[cfg(not(target_os = "linux"))]
pub fn bring_forward() -> Option<Relock> {
    None
}

impl Drop for Relock {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        {
            log::info!("locking desktop session {} again", self.session);
            if let Err(e) = loginctl(&["lock-session", &self.session]) {
                log::warn!("could not lock the desktop again: {e:#}");
            }
        }
    }
}

/// Whether logind shows `session` on its seat, or `None` if it can't say.
#[cfg(target_os = "linux")]
fn active(session: &str) -> Option<bool> {
    let out = loginctl(&["show-session", session, "--property=Active", "--value"]).ok()?;
    match out.trim() {
        "yes" => Some(true),
        "no" => Some(false),
        _ => None,
    }
}

#[cfg(target_os = "linux")]
fn loginctl(args: &[&str]) -> anyhow::Result<String> {
    use anyhow::Context;
    let out = std::process::Command::new("loginctl")
        .args(args)
        .stdin(std::process::Stdio::null())
        .output()
        .context("could not run loginctl")?;
    if !out.status.success() {
        anyhow::bail!(
            "loginctl {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}
