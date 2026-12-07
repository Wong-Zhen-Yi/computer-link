//! Keeps the host's desktop on screen for the length of a desktop session.
//!
//! Some Linux screen lockers, light-locker with LightDM for one, lock by
//! switching the seat to a greeter on another virtual terminal. The X server of
//! the signed-in desktop keeps running in the background but stops drawing, so
//! capture produces black frames. A session brings the desktop forward through
//! logind and locks it again when the session ends.
//!
//! Only a greeter or lock screen is moved aside, never another user's session.
//! While the desktop is unlocked for a session, a marker file in the control
//! folder names it. If the host dies before it locks the desktop again, the
//! supervisor (when its child exits) or the next host (at startup) locks it.

/// Locks the desktop again when dropped, if starting the session unlocked it,
/// or releases a macOS display-sleep power assertion.
#[cfg_attr(not(any(target_os = "linux", target_os = "macos")), allow(dead_code))]
pub struct Relock {
    #[cfg(target_os = "linux")]
    session: String,
    #[cfg(target_os = "macos")]
    assertion_id: u32,
    #[cfg(target_os = "macos")]
    wake_id: Option<u32>,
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
    let front = front_session(&session)?;
    if !matches!(
        property(&front, "Class").as_deref(),
        Some("greeter" | "lock-screen")
    ) {
        log::info!(
            "desktop session {session} is not on screen, but session {front} in front of it \
             is not a lock screen; leaving it"
        );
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
    // Written before the desktop is unlocked, so a crash right after still
    // leaves a way to lock it again.
    let marker = marker();
    if let Some(marker) = &marker
        && let Err(e) = crate::settings::atomic_write(marker, |file| {
            std::io::Write::write_all(file, session.as_bytes())?;
            Ok(())
        })
    {
        log::warn!("could not record that the desktop will be unlocked: {e:#}");
    }
    if let Err(e) = loginctl(&["activate", &session]) {
        log::warn!("could not bring the desktop forward: {e:#}");
        lock(&session);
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

#[cfg(target_os = "macos")]
pub fn bring_forward() -> Option<Relock> {
    use objc2_foundation::NSString;

    const K_IOPM_ASSERTION_LEVEL_ON: u32 = 255;
    const K_IOPM_USER_ACTIVE_LOCAL: u32 = 0;

    #[link(name = "IOKit", kind = "framework")]
    unsafe extern "C" {
        fn IOPMAssertionDeclareUserActivity(
            assertion_name: &NSString,
            user_type: u32,
            assertion_id: *mut u32,
        ) -> i32;
        fn IOPMAssertionCreateWithName(
            assertion_type: &NSString,
            assertion_level: u32,
            assertion_name: &NSString,
            assertion_id: *mut u32,
        ) -> i32;
    }

    let reason = NSString::from_str("Computer Link desktop session");
    let mut wake_id: u32 = 0;
    // Wake a sleeping display when a remote viewer connects.
    // SAFETY: `reason` is a valid CFString-bridged NSString and `wake_id` is writable.
    let wake_rc = unsafe {
        IOPMAssertionDeclareUserActivity(&reason, K_IOPM_USER_ACTIVE_LOCAL, &mut wake_id)
    };
    let wake_id = (wake_rc == 0).then_some(wake_id);

    let kind = NSString::from_str("PreventUserIdleDisplaySleep");
    let mut assertion_id: u32 = 0;
    // SAFETY: `kind` and `reason` are valid NSString/CFString references.
    let rc = unsafe {
        IOPMAssertionCreateWithName(&kind, K_IOPM_ASSERTION_LEVEL_ON, &reason, &mut assertion_id)
    };
    if rc == 0 {
        Some(Relock {
            assertion_id,
            wake_id,
        })
    } else {
        if let Some(id) = wake_id {
            #[link(name = "IOKit", kind = "framework")]
            unsafe extern "C" {
                fn IOPMAssertionRelease(assertion_id: u32) -> i32;
            }
            // SAFETY: `id` was created by `IOPMAssertionDeclareUserActivity`.
            unsafe {
                IOPMAssertionRelease(id);
            }
        }
        log::debug!("could not create macOS display-sleep assertion (rc={rc})");
        None
    }
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
pub fn bring_forward() -> Option<Relock> {
    None
}

impl Drop for Relock {
    fn drop(&mut self) {
        #[cfg(target_os = "linux")]
        lock(&self.session);
        #[cfg(target_os = "macos")]
        {
            #[link(name = "IOKit", kind = "framework")]
            unsafe extern "C" {
                fn IOPMAssertionRelease(assertion_id: u32) -> i32;
            }
            // SAFETY: assertion IDs were created by IOKit power management above.
            unsafe {
                IOPMAssertionRelease(self.assertion_id);
                if let Some(id) = self.wake_id {
                    IOPMAssertionRelease(id);
                }
            }
        }
    }
}

/// Locks the desktop that a host which died mid-session left unlocked, if
/// any. Safe to call any time no desktop session is running.
#[cfg(target_os = "linux")]
pub fn relock_left_unlocked() {
    let Some(marker) = marker() else {
        return;
    };
    let Ok(session) = std::fs::read_to_string(&marker) else {
        return;
    };
    let session = session.trim();
    if session.is_empty() || property(session, "Active").is_none() {
        // That login session has ended.
        let _ = std::fs::remove_file(&marker);
        return;
    }
    log::info!("a host ended without locking desktop session {session} again");
    lock(session);
}

#[cfg(not(target_os = "linux"))]
pub fn relock_left_unlocked() {}

/// Locks `session` and forgets that it was unlocked.
#[cfg(target_os = "linux")]
fn lock(session: &str) {
    log::info!("locking desktop session {session} again");
    match loginctl(&["lock-session", session]) {
        Ok(_) => {
            if let Some(marker) = marker() {
                let _ = std::fs::remove_file(marker);
            }
        }
        Err(e) => log::warn!("could not lock the desktop again: {e:#}"),
    }
}

/// The file that names a desktop unlocked for a session.
#[cfg(target_os = "linux")]
fn marker() -> Option<std::path::PathBuf> {
    crate::hosting::runtime_file("unlocked-session").ok()
}

/// The session in front of `session`'s seat.
#[cfg(target_os = "linux")]
fn front_session(session: &str) -> Option<String> {
    let seat = property(session, "Seat")?;
    let out = loginctl(&["show-seat", &seat, "--property=ActiveSession", "--value"]).ok()?;
    let front = out.trim();
    (!front.is_empty()).then(|| front.to_owned())
}

#[cfg(target_os = "linux")]
fn property(session: &str, name: &str) -> Option<String> {
    let out = loginctl(&[
        "show-session",
        session,
        &format!("--property={name}"),
        "--value",
    ])
    .ok()?;
    let value = out.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

/// Whether logind shows `session` on its seat, or `None` if it can't say.
#[cfg(target_os = "linux")]
fn active(session: &str) -> Option<bool> {
    match property(session, "Active")?.as_str() {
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
