# Launch-log error fixes

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Stop the failures recorded in launcher and host logs on this Linux PC, room-pc, rbn, and the MacBook.

**Architecture:** Four independent fixes. The host's video sender must not poll a Tokio oneshot after it has already completed. Windows PowerShell children must not write CLIXML into `launcher.log`. Linux display settings must open the desktop the session is actually running. macOS must say when Screen Recording is missing, and must not warn about Linux-only stats-HUD code. A wide Linux desktop must not spend the startup budget on hardware encoders that reject the frame.

**Tech Stack:** Rust 2024, Tokio, GStreamer on Linux, PowerShell on Windows, CoreGraphics on macOS. Tests are `cargo test --release` module filters. No protocol changes.

## Global Constraints

- Linux, Windows, and macOS stay in one binary. Platform-only code stays behind `cfg`.
- Postcard encodes `Request` and `Reply` by index. Do not add, reorder, or remove variants.
- Do not restart the installed background host. Tests must not call `cl config` without `--check`.
- LAN sessions still require a ticket or a saved LAN key.
- Log lines that are only a dead path (QUIC idle timeout, "Tailscale reports … as offline", repeated "no shared LAN") are not part of this plan. Keepalives are already 2s and the idle timeout is 20s (`src/net.rs`). Those lines mean the path stopped answering.

## What the logs actually showed

| Machine | Evidence | Task |
|---|---|---|
| This Linux host | `host.log` 2026-12-09 20:55:17, `tokio-rt-worker` panicked `called after complete` during a live room-pc session. The process kept running. | 1 |
| room-pc | `launcher.log` contains `#< CLIXML` and `Preparing modules for first use` between normal lines, next to virtual-display activity. | 2 |
| This Linux host | `host.log` 20:53, `gnome-control-center` printed `only supported under GNOME and Unity, exiting` when room-pc sent Open Settings. The host still reported success. | 3 |
| Mac | `host.log` 03:24:03 `refused a screen preview: could not capture the screen: no picture within 6s`. Background update at 04:12:38 warned `unused variable: size` and `method enabled is never used`. | 4 |
| This Linux host | 23:51:39 `nvh264enc`, `nvautogpuh264enc`, and `vulkanh264enc` each failed with `Internal data stream error` on a 5760x1080 desktop, then `x264enc` worked. The next 1920x1080 session used `nvh264enc`. | 5 |

Left alone on purpose: empty `launcher.log` on this Linux PC (the open GUI has not written a line), duplicate "direct LAN path" lines (two real connects; the room-pc pair has different round trips), rbn's "no shared LAN" info lines, and update/session lines that say `connection lost: timed out`.

---

### Task 1: Oneshot cancel must not panic

**Files:**
- Modify: `src/framelink.rs` (`cancelled` around line 130, and the `try_recv` at line 48)
- Test: `src/framelink.rs` module `tests`

**Interfaces:**
- Consumes: `tokio::sync::oneshot::Receiver<()>`
- Produces: `async fn cancelled(cancel: &mut oneshot::Receiver<()>)` — returns when a value arrives, pending forever when the sender is gone or the receiver was already taken. Never panics.

Tokio 1.54 panics in `Receiver::poll` with `called after complete` once `inner` is `None`. `try_recv` sets `inner` to `None` on both `Ok` and `Closed`. The send loop ignores `Closed` and then polls the same receiver as a future. `cancelled` can also be entered again from `write_frame` after an earlier poll already finished the receiver.

- [ ] **Step 1: Write the failing test**

Add this inside `src/framelink.rs` `mod tests`:

```rust
#[tokio::test]
async fn a_dropped_cancel_sender_can_be_polled_twice_without_panic() {
    let (tx, mut rx) = tokio::sync::oneshot::channel::<()>();
    drop(tx);
    assert!(matches!(
        rx.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Closed)
    ));
    let first = tokio::time::timeout(Duration::from_millis(30), cancelled(&mut rx)).await;
    let second = tokio::time::timeout(Duration::from_millis(30), cancelled(&mut rx)).await;
    assert!(first.is_err(), "a dropped sender is not a cancel");
    assert!(second.is_err(), "polling again must not panic");
}

#[tokio::test]
async fn a_cancel_signal_still_resolves() {
    let (tx, mut rx) = tokio::sync::oneshot::channel::<()>();
    tx.send(()).unwrap();
    tokio::time::timeout(Duration::from_millis(200), cancelled(&mut rx))
        .await
        .expect("cancel signal");
}
```

- [ ] **Step 2: Run the test to verify it fails**

Run: `cargo test --release framelink::tests::a_dropped_cancel_sender -- --nocapture`

Expected: panic `called after complete`.

- [ ] **Step 3: Replace `cancelled`**

```rust
/// Resolves once the frame is cancelled. Pending forever if the sender went
/// away or this receiver was already taken. `Receiver` as a `Future` panics
/// if polled after it has completed, including after `try_recv` saw `Closed`.
async fn cancelled(cancel: &mut oneshot::Receiver<()>) {
    use tokio::sync::oneshot::error::TryRecvError;
    match cancel.try_recv() {
        Ok(()) => return,
        Err(TryRecvError::Closed) => std::future::pending().await,
        Err(TryRecvError::Empty) => {}
    }
    if cancel.await.is_err() {
        std::future::pending().await;
    }
}
```

In the send loop, a dropped sender is not a user cancel. Skip the frame without counting it, and do not poll the receiver again:

```rust
match cancel.try_recv() {
    Ok(()) => {
        if let Some(t) = &telemetry {
            t.record_cancelled();
        }
        continue;
    }
    Err(TryRecvError::Closed) => continue,
    Err(TryRecvError::Empty) => {}
}
```

- [ ] **Step 4: Run the tests**

Run: `cargo test --release framelink::tests -- --test-threads=8`

Expected: PASS, including `a_cancelled_frame_is_skipped_and_later_frames_still_arrive`.

- [ ] **Step 5: Commit**

```bash
git add src/framelink.rs
git commit -m "Stop video cancel from polling a finished oneshot."
```

---

### Task 2: Keep PowerShell CLIXML out of launcher.log

**Files:**
- Modify: `src/config.rs` (`encoded_command` callers that build a script, and a new helper next to it)
- Modify: `src/virtual_display/windows.rs` (the `powershell.exe` `.status()` calls near lines 185 and 384)
- Modify: `src/gui/internet_sharing/windows.rs` (`powershell`, line 125)
- Test: `src/config.rs` existing windows tests, or a small `#[cfg(test)]` next to the helper

**Interfaces:**
- Produces: `pub(crate) fn powershell_script(body: &str) -> String` which prefixes silence for progress records. `pub(crate) fn powershell_command(body: &str) -> std::process::Command` which uses `-NoProfile -NonInteractive -EncodedCommand` and sets stderr to `Stdio::piped()` so a `.status()` call cannot inherit the launcher log.

PowerShell writes `#< CLIXML` and progress records such as `Preparing modules for first use` onto stderr when stderr is not a console. The launcher redirects its own stderr to `launcher.log`, and `Command::status()` inherits that handle. room-pc's launcher log has that XML in the middle of LAN lines, beside virtual-display work.

- [ ] **Step 1: Write the failing test**

```rust
#[test]
fn powershell_script_silences_progress_records() {
    let script = powershell_script("Get-Date");
    assert!(script.starts_with("$ProgressPreference = 'SilentlyContinue'"));
    assert!(script.contains("Get-Date"));
}
```

- [ ] **Step 2: Run it**

Run: `cargo test --release powershell_script_silences_progress_records -- --nocapture`

Expected: FAIL, function not found.

- [ ] **Step 3: Implement**

In `src/config.rs`, available on Windows and in tests:

```rust
pub(crate) fn powershell_script(body: &str) -> String {
    format!("$ProgressPreference = 'SilentlyContinue'\r\n{body}")
}

#[cfg(windows)]
pub(crate) fn powershell_command(body: &str) -> std::process::Command {
    let encoded = encoded_command(&powershell_script(body));
    let mut command = std::process::Command::new("powershell.exe");
    command
        .args(["-NoProfile", "-NonInteractive", "-EncodedCommand", &encoded])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    command
}
```

Point `virtual_display/windows.rs` `.status()` launches and `gui/internet_sharing/windows.rs::powershell` at `powershell_command` / `powershell_script`. Do not drop stderr on the signing path that reads `output.stderr` into the error string. That path already uses `.output()`, which does not inherit the launcher log; it still needs the progress prefix so a failure string is not CLIXML.

- [ ] **Step 4: Run the test**

Run: `cargo test --release powershell_script_silences_progress_records`

Expected: PASS. On Linux this helper still compiles for the test; gate the `Command` constructor with `#[cfg(windows)]`.

- [ ] **Step 5: Commit**

```bash
git add src/config.rs src/virtual_display/windows.rs src/gui/internet_sharing/windows.rs
git commit -m "Stop PowerShell progress records landing in the launcher log."
```

---

### Task 3: Open the display settings app for this desktop

**Files:**
- Modify: `src/display_topology/linux/mod.rs` (`open_display_settings`, line 445)
- Test: `src/display_topology/linux/mod.rs` unit tests

**Interfaces:**
- Produces: `fn display_setting_commands(desktop: &str) -> &'static [&'static [&'static str]]`

`Command::spawn` returns `Ok` when `gnome-control-center` exists, even on KDE, where it prints `only supported under GNOME and Unity, exiting` and quits. That stderr is the host's stderr, so it lands in `host.log`. The function then returns success and never tries `systemsettings`.

- [ ] **Step 1: Write the failing test**

```rust
#[test]
fn kde_does_not_open_gnome_control_center_first() {
    let cmds = display_setting_commands("KDE");
    assert_eq!(cmds[0][0], "systemsettings");
    assert!(!cmds.iter().any(|c| c[0] == "gnome-control-center"));
}

#[test]
fn gnome_opens_gnome_control_center() {
    let cmds = display_setting_commands("ubuntu:GNOME");
    assert_eq!(cmds[0], ["gnome-control-center", "display"].as_slice());
}
```

- [ ] **Step 2: Run it**

Run: `cargo test --release display_setting_commands -- --nocapture`

Expected: FAIL, function not found.

- [ ] **Step 3: Implement**

```rust
fn display_setting_commands(desktop: &str) -> &'static [&'static [&'static str]] {
    let desktop = desktop.to_ascii_lowercase();
    if desktop.contains("kde") {
        &[
            &["systemsettings", "kcm_kscreen"],
            &["systemsettings5", "kcm_kscreen"],
        ]
    } else if desktop.contains("xfce") {
        &[&["xfce4-display-settings"]]
    } else if desktop.contains("mate") {
        &[&["mate-display-properties"]]
    } else if desktop.contains("gnome") || desktop.contains("unity") {
        &[&["gnome-control-center", "display"]]
    } else {
        &[
            &["systemsettings", "kcm_kscreen"],
            &["systemsettings5", "kcm_kscreen"],
            &["xfce4-display-settings"],
            &["mate-display-properties"],
            &["gnome-control-center", "display"],
        ]
    }
}

fn open_display_settings() -> Result<()> {
    let desktop = std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default();
    for cmd in display_setting_commands(&desktop) {
        let mut child = match std::process::Command::new(cmd[0])
            .args(&cmd[1..])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
        {
            Ok(child) => child,
            Err(_) => continue,
        };
        // A binary that exits immediately is the wrong desktop's tool.
        std::thread::sleep(std::time::Duration::from_millis(400));
        match child.try_wait() {
            Ok(None) => return Ok(()),
            Ok(Some(status)) if status.success() => return Ok(()),
            _ => continue,
        }
    }
    bail!("Could not open a display settings app on this Linux desktop.")
}
```

`Ok(Some(success))` covers a settings app that hands off to an existing process and exits 0. A non-zero immediate exit tries the next command.

- [ ] **Step 4: Run the tests**

Run: `cargo test --release display_topology::linux -- --test-threads=8`

Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/display_topology/linux/mod.rs
git commit -m "Open the display settings app for the running desktop."
```

Update `docs/design.md` only if it names `gnome-control-center` as the Linux settings launch. It currently does not.

---

### Task 4: macOS preview permission and the two compile warnings

**Files:**
- Modify: `src/preview.rs` (`capture`, line 215)
- Modify: `src/client.rs` (`WindowEvent::Resized`, around line 2379)
- Modify: `src/client/stats_hud.rs` (`enabled`, line 444)
- Test: `src/preview.rs` if a pure helper is split out; otherwise the cfg change is checked with `cargo check`

**Interfaces:**
- Consumes: `CGPreflightScreenCaptureAccess` (already used in `src/config.rs` `permissions`)
- Produces: `fn screen_recording_denied() -> Option<&'static str>` on macOS, `None` elsewhere

The Mac host refused a preview with `no picture within 6s`. That wait is `FIRST_WITHIN` in `preview.rs`. Screen Recording is only checked during `cl config`, not when a preview starts, so a denial looks like a timeout. The same build warned because `WindowEvent::Resized(size)` uses `size` only inside `#[cfg(target_os = "linux")]`, and `StatsHud::enabled` is only called from those linux blocks.

- [ ] **Step 1: Silence the warnings in a way that still compiles on Linux**

```rust
WindowEvent::Resized(size) => {
    if let Some(m) = &mut self.media {
        #[cfg(target_os = "linux")]
        if self.stats_hud.enabled() {
            m.update_stats_border(size, None);
        }
        #[cfg(not(target_os = "linux"))]
        let _ = size;
        m.overlay.expose();
    }
```

On `StatsHud::enabled`:

```rust
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(super) fn enabled(&self) -> bool {
    self.enabled
}
```

- [ ] **Step 2: Refuse a preview before the 6s wait when Screen Recording is off**

```rust
fn screen_recording_denied() -> Option<&'static str> {
    #[cfg(target_os = "macos")]
    {
        #[link(name = "CoreGraphics", kind = "framework")]
        unsafe extern "C" {
            fn CGPreflightScreenCaptureAccess() -> bool;
        }
        // SAFETY: no arguments, read-only TCC query.
        if unsafe { CGPreflightScreenCaptureAccess() } {
            None
        } else {
            Some(
                "Screen Recording is not granted. Allow Computer Link in System Settings > Privacy & Security > Screen & System Audio Recording.",
            )
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}
```

Call it at the start of `capture`. On `Some(why)`, return `Err(anyhow!(why))` before `Pipe::parse`. `serve` already turns that into `refused a screen preview: could not capture the screen: …`.

When the 6s timeout still fires, keep `no picture within 6s`. Do not claim the display was asleep. Permission denied and a sleeping panel are different failures, and this split is what the log was missing.

- [ ] **Step 3: Check**

Run: `cargo test --release preview:: -- --test-threads=8` and `cargo clippy --release --all-targets -- -D warnings` is too wide if the tree already warns. At least `cargo check --release --tests` must stay clean of the `size` and `enabled` warnings. Those two warnings are macOS-only; on this Linux machine confirm the `cfg` still typechecks by reading that `size` remains used in the linux block.

- [ ] **Step 4: Commit**

```bash
git add src/preview.rs src/client.rs src/client/stats_hud.rs
git commit -m "Report missing Mac screen-recording permission and drop unused Linux HUD warnings."
```

---

### Task 5: Skip hardware encoders that cannot take the desktop

**Files:**
- Modify: `src/media.rs` (new helper next to `encoder_candidates`)
- Modify: `src/host/mod.rs` (`start_video`, the encoder loop around line 1377)
- Test: `src/media.rs` tests

**Interfaces:**
- Produces: `pub(crate) fn hardware_h264_edge_limit(encoder: &str) -> Option<u32>` and `pub(crate) fn frame_fits(width: u32, height: u32, limit: Option<u32>) -> bool`

On 2026-12-09 23:51:39 the whole X screen was 5760x1080. `nvh264enc`, `nvautogpuh264enc`, and `vulkanh264enc` each failed with `Internal data stream error` before any frame size was logged. `x264enc` then streamed that desktop. The following 1920x1080 session used `nvh264enc` successfully. NVENC H.264 on this GPU class rejects an edge above 4096. The fallback works, but it burns the startup budget and leaves three warnings.

`displays::choose` returns `None` when the viewer did not pick a monitor, which is this case. The size has to come from `displays::list()`: the bounding box of every `Screen` (`max(x + width) - min(x)`, same for y).

- [ ] **Step 1: Write the failing test**

```rust
#[test]
fn nvenc_refuses_a_desktop_wider_than_4096() {
    assert_eq!(hardware_h264_edge_limit("nvh264enc"), Some(4096));
    assert_eq!(hardware_h264_edge_limit("nvautogpuh264enc"), Some(4096));
    assert_eq!(hardware_h264_edge_limit("vulkanh264enc"), Some(4096));
    assert_eq!(hardware_h264_edge_limit("x264enc"), None);
    assert!(!frame_fits(5760, 1080, Some(4096)));
    assert!(frame_fits(1920, 1080, Some(4096)));
    assert!(frame_fits(5760, 1080, None));
}
```

- [ ] **Step 2: Run it**

Run: `cargo test --release nvenc_refuses_a_desktop_wider_than_4096 -- --nocapture`

Expected: FAIL, functions not found.

- [ ] **Step 3: Implement**

```rust
/// H.264 hardware encoders in this build's GStreamer set reject an edge
/// above 4096. Software encoders have no such cap here.
pub(crate) fn hardware_h264_edge_limit(encoder: &str) -> Option<u32> {
    match encoder {
        "nvh264enc" | "nvautogpuh264enc" | "vulkanh264enc" => Some(4096),
        _ => None,
    }
}

pub(crate) fn frame_fits(width: u32, height: u32, limit: Option<u32>) -> bool {
    limit.is_none_or(|limit| width <= limit && height <= limit)
}
```

In `start_video`, before `try_video`, when `frame_fits` is false:

```rust
log::info!(
    "encoder {enc} skipped: desktop is {width}x{height}, above its {limit}px edge"
);
continue;
```

Compute `width` and `height` once from `capture` when it has a non-zero size, otherwise from the bounding box of `crate::displays::list()`. If the list is empty, do not skip; keep today's try-and-fallback.

- [ ] **Step 4: Run the tests**

Run: `cargo test --release media::tests::nvenc_refuses_a_desktop_wider_than_4096 host::tests -- --test-threads=8`

Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/media.rs src/host/mod.rs
git commit -m "Skip hardware encoders that cannot take a wide desktop."
```

Mention the 4096 edge in `docs/design.md` next to the encoder candidate list, in one sentence.

---

## Self-review

- Task 1 covers the oneshot panic. Task 2 covers the room-pc CLIXML. Task 3 covers gnome-control-center on this host. Task 4 covers the Mac preview refusal text and the two rustc warnings from that Mac's background build. Task 5 covers the three encoder warnings that preceded a successful x264 session.
- QUIC timeouts, empty Linux `launcher.log`, and repeated LAN info lines have no task. They are not the defects above.
- `cancelled`, `powershell_script`, `display_setting_commands`, `frame_fits`, and `hardware_h264_edge_limit` keep the same names in every step.
