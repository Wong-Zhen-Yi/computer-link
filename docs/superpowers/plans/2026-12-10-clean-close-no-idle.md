# Clean close and update without waiting for idle

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Closing Computer Link, ending a session, or switching to an installed update finishes in a few seconds, and an update builds and restarts without waiting for the PC to be idle.

**Architecture:** The host already closes its QUIC endpoint on stop, and `Pipe` / `seat::Relock` already clean up on drop. What hangs is the wait afterward: `listen` joins every worker with no deadline, `Desktop::stop` relocks only after GStreamer and the input thread have finished, and the launcher kills session children 300 ms after asking them to exit. An update then refuses to restart until `idle_for_update` is true (no session, host not `Busy`, no full-screen app on Windows). Remove that gate. Bound the stop path so the old process releases the desktop and exits, and have a viewer whose host closed with `host stopped` reconnect for the 20 s it already allows after a timeout.

**Tech Stack:** Rust 2024, Tokio, Quinn, eframe. Tests are `cargo test --release` filters. No protocol change.

## Global Constraints

- Linux, Windows, and macOS stay in one binary. Platform-only code stays behind `cfg`.
- Postcard encodes `Request` and `Reply` by index. Do not add, reorder, or remove variants.
- Do not restart the installed background host. Tests must not call `cl config` without `--check`, and must not run `cl config` in a way that restarts hosting.
- LAN sessions still require a ticket or a saved LAN key.
- A plain `cl` in a terminal still asks before it closes a launcher that has a session, backup, or update build (`launcher::reopen_detached`). This plan does not remove that prompt.
- Builds started by the launcher stay at low priority (`setpriority` on Linux, `IDLE_PRIORITY_CLASS` on Windows).
- A commit named in `update.json` as failed still waits for a click (`update::failed_before`).
- The supervisor still waits until `update::in_progress()` is false, so it does not exec a binary that an install is still writing. `Program::replaced` stays the signal that the new file is in place.

## What is wrong today

| Path | What it does | Why that loses |
|---|---|---|
| `host::listen` after stop | `endpoint.close(0, b"host stopped")`, then `workers.join_next()` with no deadline | A session stuck in `Desktop::stop` (GStreamer `set_state(Null)`, `injector.join()`) never lets the process return. The supervisor SIGKILLs or `TerminateProcess`s at 5 s. |
| `Desktop::stop` | Drops capture, joins the injector, then drops `seat::Relock` | If the join hangs, the seat stays unlocked and held keys stay down until the process is killed, which skips `Drop`. |
| `Gui::on_exit` | `Proc::stop` (SIGINT, then kill after 2 s) on a background thread, then `sleep(300 ms)` | The parent exits while the viewer is still sending `bye`. Windows `Proc::stop` skips straight to `kill`, so the host sees a timeout instead of `viewer closed the connection ("bye")`. |
| `client::survey` | `endpoint.wait_idle().await` with no deadline | `cl devices` can sit forever after the table is printed. |
| `Gui::idle_for_update` | False while a session, transfer, backup, remote update, `State::Busy` host, or (Windows) full-screen app is up | The header says **Updates when idle**. The build and the restart wait. |
| `replaced_while_idle` on Linux, Windows, and macOS | Also requires the managed host not be `State::Busy` | A remote or automatic install sits on disk until the desktop session ends. Activity on the other computer says the update is waiting for the host to restart. |
| `host::propagate_updates` | Skips `install_for_host_auto` while `in_session` or `fullscreen_app()` | The background host will not even build during a session. |

A viewer already reconnects for 20 s on `ConnectionError::TimedOut` (`client::reconnect`). A host that closes with `b"host stopped"` currently ends the session instead. After this plan, that close uses the same reconnect, so an update restart does not make the user click Connect again.

---

### Task 1: Host stop returns, and the seat locks before the slow teardown

**Files:**
- Modify: `src/host/mod.rs` (`listen` drain around lines 229-242, `Desktop::stop` around lines 2102-2129)
- Modify: `src/lib.rs` (`Command::Host` around lines 396-409)
- Test: `src/host/mod.rs` module `tests`

**Interfaces:**
- Consumes: `tokio::task::JoinSet<()>`, `endpoint.close`, `seat::Relock`, `seat::relock_left_unlocked`
- Produces: `pub(super) async fn drain_workers(workers: &mut tokio::task::JoinSet<()>, budget: std::time::Duration)`. `listen` calls it with `STOP_BUDGET` (3 s). `Command::Host` calls `runtime.shutdown_timeout(Duration::from_secs(1))` and then `std::process::exit` so a GStreamer thread that ignored the stop flag cannot keep the process alive after `listen` has returned.

`Pipe::drop` already sets the pipeline to `Null` and wakes the bus. `seat::Relock::drop` locks the desktop on Linux and releases the sleep assertion on macOS. The next host also calls `relock_left_unlocked` at startup. This task makes the current process reach those drops, then exit, inside the supervisor's existing 5 s wait.

- [ ] **Step 1: Write the failing test**

Add this inside `src/host/mod.rs` `mod tests`. Import `std::time::Duration` and `tokio::task::JoinSet` in that module if they are not already in scope.

```rust
#[tokio::test]
async fn drain_workers_returns_after_the_budget_when_a_worker_never_finishes() {
    let mut workers = JoinSet::new();
    workers.spawn(std::future::pending::<()>());
    let budget = Duration::from_millis(50);
    let started = tokio::time::Instant::now();
    drain_workers(&mut workers, budget).await;
    let elapsed = started.elapsed();
    assert!(
        elapsed >= budget && elapsed < Duration::from_millis(500),
        "drain took {elapsed:?}, budget {budget:?}"
    );
}
```

- [ ] **Step 2: Run the test to verify it fails**

Run: `cargo test --release drain_workers_returns_after_the_budget -- --nocapture`

Expected: FAIL, `drain_workers` is not defined.

- [ ] **Step 3: Drain workers on a budget, relock first, and exit the host process**

In `src/host/mod.rs`, next to `listen`:

```rust
const STOP_BUDGET: std::time::Duration = std::time::Duration::from_secs(3);

/// Waits until every worker has finished, or `budget` has passed.
/// Workers still running are aborted. Their `Drop` runs if it returns
/// quickly. A `Drop` that blocks in GStreamer is abandoned when the host
/// process exits (`Command::Host`).
pub(super) async fn drain_workers(
    workers: &mut tokio::task::JoinSet<()>,
    budget: std::time::Duration,
) {
    let deadline = tokio::time::Instant::now() + budget;
    loop {
        if workers.is_empty() {
            return;
        }
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        if left.is_zero() {
            log::warn!(
                "{} host worker(s) still running after {} ms",
                workers.len(),
                budget.as_millis()
            );
            workers.abort_all();
            return;
        }
        tokio::select! {
            _ = tokio::time::sleep(left) => {
                log::warn!(
                    "{} host worker(s) still running after {} ms",
                    workers.len(),
                    budget.as_millis()
                );
                workers.abort_all();
                return;
            }
            joined = workers.join_next() => {
                if joined.is_none() {
                    return;
                }
            }
        }
    }
}
```

Replace the unbounded join in `listen` (the loop that starts `while let Some(result) = workers.join_next().await`) with:

```rust
        endpoint.close(0u32.into(), reason);
        drain_workers(&mut workers, STOP_BUDGET).await;
        if stopping {
            // A worker aborted mid-session may not have dropped `Relock`.
            // The marker covers a host that died while the desktop was unlocked.
            tokio::task::spawn_blocking(crate::seat::relock_left_unlocked).await.ok();
            break;
        }
```

Keep the existing `publish(&state, hosting::State::Stopped)` after the listen loop.

In `Desktop::stop`, drop `relock` (or stash it for a takeover) before the blocking teardown. The input sender is already dropped, which tells the injector to release keys and return. Wait up to 1 s for that join. A stuck injector must not sit in `listen`'s drain: the helper thread keeps the `JoinHandle`, and `Command::Host` exits the process if shutdown itself sticks.

Leave `EncoderControl::drop` as it is. It sets `stopped` and joins a thread that waits on a condvar, so it returns as soon as it is not inside `set_bitrate`. Forgetting that `JoinHandle` would let the thread use the encoder element while `VideoOut` drops it.

```rust
    async fn stop(self, shared: &Shared) {
        let Desktop {
            video,
            pipes,
            cancelled,
            input,
            injector,
            relock,
            pointer,
            ..
        } = self;
        cancelled.store(true, Ordering::Release);
        drop(input);
        if shared.takeover_waiting() {
            shared.stash_relock(relock);
        } else {
            drop(relock);
        }
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = injector.join();
            let _ = done_tx.send(());
        });
        let _ = done_rx.recv_timeout(Duration::from_secs(1));
        let _ = tokio::time::timeout(
            Duration::from_secs(2),
            tokio::task::spawn_blocking(move || {
                drop(video);
                drop(pointer);
                drop(pipes);
            }),
        )
        .await;
    }
```

In `src/lib.rs`, replace the `Command::Host` arm's `host_runtime()?.block_on(...)`. `shutdown_timeout` can still wait on a blocking thread inside `Pipe::drop`. A watchdog exits the process anyway, after `listen` has already called `relock_left_unlocked`.

```rust
            let runtime = host_runtime()?;
            let result = runtime.block_on(host::run(host::Options { port, encoder }));
            let code = if result.is_ok() { 0 } else { 1 };
            if let Err(e) = &result {
                eprintln!("[cl ERROR] {e:#}");
            }
            std::thread::spawn(move || {
                std::thread::sleep(std::time::Duration::from_secs(2));
                std::process::exit(code);
            });
            runtime.shutdown_timeout(std::time::Duration::from_secs(1));
            std::process::exit(code);
```

`std::process::exit` here is the host child only. The supervisor is a different process and still uses its 5 s wait, then kill. Do not add `process::exit` to `background-host`, `gui`, or `connect`. A normal session end does not take this path. The host stays up, and a stuck injector from that session is the helper thread above, not a blocked `listen`.

- [ ] **Step 4: Run the test to verify it passes**

Run: `cargo test --release drain_workers_returns_after_the_budget -- --nocapture`

Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/host/mod.rs src/lib.rs
git commit -m "$(cat <<'EOF'
Bound host shutdown so a stuck session cannot hold the process.

EOF
)"
```

---

### Task 2: The viewer says goodbye, and the launcher waits for it

**Files:**
- Modify: `src/client.rs` (`read_commands` around lines 1348-1378, `run` after `event_loop.run_app` around lines 173-177, `survey` `endpoint.wait_idle()` at line 1138)
- Modify: `src/gui.rs` (`Proc::stop` around lines 492-520, `Gui::on_exit` around lines 2291-2301)
- Test: `src/client.rs` existing test module, or a new `mod tests` at the bottom of the file

**Interfaces:**
- Consumes: launcher children already spawn `connect` with piped stdin (`Proc::spawn`). `read_commands` already ignores a terminal stdin, so Ctrl+C in `cl connect` is unchanged.
- Produces: `fn command_event(line: &str) -> Option<UserEvent>`. `"quit"` is `UserEvent::Ended("closed".into())`. `Proc::stop` writes `quit\n`, waits, then kills. `client::run` waits up to 1 s for `conn.closed()` after the window loop returns.

`UserEvent::Ended` already sends `ReleaseAll`, `conn.close(0, b"bye")`, and `event_loop.exit()`.

- [ ] **Step 1: Write the failing test**

```rust
#[test]
fn quit_command_ends_the_session() {
    match command_event("quit") {
        Some(UserEvent::Ended(reason)) => assert_eq!(reason, "closed"),
        other => panic!("expected Ended, got {other:?}"),
    }
    assert!(command_event("not-a-command").is_none());
}
```

`UserEvent` must be comparable in the test. If it does not derive `Debug`, match on `Ended` only and do not print the other arm with `{:?}`. Add `Debug` on `UserEvent` only if the match needs it and the type does not already have it.

- [ ] **Step 2: Run the test to verify it fails**

Run: `cargo test --release quit_command_ends_the_session -- --nocapture`

Expected: FAIL, `command_event` is not defined.

- [ ] **Step 3: Parse `quit`, flush the close, and wait in the parent**

In `src/client.rs`, replace the inline `match line.trim()` in `read_commands` with a call to:

```rust
fn command_event(line: &str) -> Option<UserEvent> {
    match line.trim() {
        "quit" => Some(UserEvent::Ended("closed".into())),
        "mute" => Some(UserEvent::Mute(Some(true))),
        "unmute" => Some(UserEvent::Mute(Some(false))),
        "toggle-mute" => Some(UserEvent::Mute(None)),
        "show" => Some(UserEvent::Show(None)),
        other => {
            if let Some(picture) = media::Picture::from_command(other) {
                Some(UserEvent::Picture(picture))
            } else {
                other
                    .strip_prefix("show ")
                    .and_then(|id| id.parse().ok())
                    .map(UserEvent::Show)
            }
        }
    }
}
```

`read_commands` becomes:

```rust
        for line in std::io::stdin().lock().lines().map_while(Result::ok) {
            let Some(event) = command_event(&line) else {
                log::debug!("unknown command {line:?}");
                continue;
            };
            if proxy.send_event(event).is_err() {
                return;
            }
        }
```

After `event_loop.run_app(&mut app)?;` in `client::run`, and before reading `app.error`:

```rust
    app.conn.close(0u32.into(), b"bye");
    let conn = app.conn.clone();
    app.rt.block_on(async move {
        let _ = tokio::time::timeout(Duration::from_secs(1), conn.closed()).await;
    });
    app.rt.shutdown_timeout(Duration::from_millis(200));
```

In `client::survey`, replace `endpoint.wait_idle().await` with:

```rust
    let _ = tokio::time::timeout(Duration::from_secs(1), endpoint.wait_idle()).await;
```

In `src/gui.rs`, change `Proc::stop` so the caller waits. The function stays synchronous. `on_exit` runs on the UI thread, and a 2 s cap there is the difference between a host that sees `bye` and a host that sees a timeout.

```rust
    fn stop(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        self.stopped = true;
        self.exited.get_or_insert_with(|| "Stopped".into());
        if let Some(mut stdin) = self.stdin.take() {
            use std::io::Write;
            let _ = stdin.write_all(b"quit\n");
            let _ = stdin.flush();
        }
        let deadline = Instant::now() + Duration::from_secs(2);
        while Instant::now() < deadline {
            if matches!(child.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = child.kill();
        let _ = child.wait();
    }
```

Delete the Unix-only SIGINT path. `quit` on stdin is the same request on Linux, macOS, and Windows. Remove the `std::thread::spawn` wrapper so `stop` does not return while the child is still running.

`Gui::on_exit` keeps the loop over `self.sessions` and the foreground-host `stop` on non-desktop targets. Delete the `std::thread::sleep(Duration::from_millis(300))`. `Proc::stop` now waits itself.

- [ ] **Step 4: Run the test to verify it passes**

Run: `cargo test --release quit_command_ends_the_session -- --nocapture`

Expected: PASS.

Also run: `cargo test --release client:: -- --test-threads=8`

Expected: existing client tests still pass. `survey`'s timeout has no unit test. That is a one-line deadline around an I/O wait.

- [ ] **Step 5: Commit**

```bash
git add src/client.rs src/gui.rs
git commit -m "$(cat <<'EOF'
Let the viewer finish its QUIC close before the process exits.

EOF
)"
```

---

### Task 3: A viewer reconnects when the host stops to update

**Files:**
- Modify: `src/client.rs` (`StreamEnded` arm around lines 2305-2318)
- Test: `src/client.rs` `mod tests`

**Interfaces:**
- Consumes: `begin_reconnect` (already retries `locate` + `connect` for 20 s). Host `listen` already closes with `b"host stopped"` and error code 0. User close, `quit`, and Ctrl+C call `Ended` directly and do not go through this arm.
- Produces: `fn host_is_restarting(conn: &quinn::Connection) -> bool`.

- [ ] **Step 1: Write the failing test**

Quinn's `ConnectionError::ApplicationClosed` is not something this test can build without a socket. Test the reason bytes through a small helper that does not need a connection:

```rust
#[test]
fn host_stopped_reason_is_the_restart_close() {
    assert!(is_host_restart_reason(0, b"host stopped"));
    assert!(!is_host_restart_reason(0, b"bye"));
    assert!(!is_host_restart_reason(0, b"desktop session ended"));
    assert!(!is_host_restart_reason(1, b"host stopped"));
}
```

- [ ] **Step 2: Run the test to verify it fails**

Run: `cargo test --release host_stopped_reason_is_the_restart_close -- --nocapture`

Expected: FAIL, `is_host_restart_reason` is not defined.

- [ ] **Step 3: Reconnect only for that close**

```rust
fn is_host_restart_reason(code: u32, reason: &[u8]) -> bool {
    code == 0 && reason == b"host stopped"
}

fn host_is_restarting(conn: &quinn::Connection) -> bool {
    match conn.close_reason() {
        Some(quinn::ConnectionError::ApplicationClosed(close)) => is_host_restart_reason(
            u32::try_from(u64::from(close.error_code)).unwrap_or(u32::MAX),
            close.reason.as_ref(),
        ),
        _ => false,
    }
}
```

`quinn::VarInt` converts to `u64` via `From`. If that conversion does not compile against this crate's Quinn, match `close.error_code == 0u32.into()` inside `host_is_restarting` and keep `is_host_restart_reason` as the tested predicate. Do not duplicate the byte check in the event arm.

In the `UserEvent::StreamEnded` arm, before the `TimedOut` reconnect:

```rust
                if host_is_restarting(&self.conn) {
                    self.begin_reconnect("host is restarting");
                } else if matches!(
                    self.conn.close_reason(),
                    Some(quinn::ConnectionError::TimedOut)
                ) {
                    self.begin_reconnect("connection timed out");
                } else {
                    self.user_event(event_loop, UserEvent::Ended(reason));
                }
```

Leave the takeover check above this. A takeover must still end the session.

`begin_reconnect` drops `media`, which drops `Pipe`. That is the viewer's half of the clean close.

- [ ] **Step 4: Run the test to verify it passes**

Run: `cargo test --release host_stopped_reason_is_the_restart_close -- --nocapture`

Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/client.rs
git commit -m "$(cat <<'EOF'
Reconnect the viewer when the host closes to restart.

EOF
)"
```

---

### Task 4: Build and restart as soon as the new program is installed

**Files:**
- Modify: `src/hosting/mod.rs` (add `switch_to_replaced`)
- Modify: `src/hosting/linux.rs` (`replaced_while_idle` around lines 821-833)
- Modify: `src/hosting/windows.rs` (`replaced_while_idle` around lines 649-658)
- Modify: `src/hosting/macos.rs` (`replaced_while_idle` around lines 706-718)
- Modify: `src/host/updates.rs` (the `self_update` guard around lines 118-125, and the log line that says the host will restart when idle)
- Modify: `src/gui/updates.rs` (`update_available_label`, `watch_updates`, `poll_updates`, `update_control` copy, module docs)
- Modify: `src/update.rs` (delete `fullscreen_app` if nothing calls it after this task)
- Test: `src/hosting/mod.rs` and `src/gui/updates.rs` `mod tests`

**Interfaces:**
- Consumes: `Program::replaced`, `update::in_progress`, `update::failed_before`, `Updates::Installed`, `update::restart_launcher`
- Produces: `pub(crate) fn switch_to_replaced(replaced: bool, update_in_progress: bool) -> bool` in `src/hosting/mod.rs`. True only when `replaced && !update_in_progress`. The host's `State::Busy` is not an argument.

`idle_for_restart` stays. It answers a plain `cl`, which still asks. `idle_for_update`, `Watch.idle`, and `Watch.told_waiting` go away.

- [ ] **Step 1: Write the failing tests**

In `src/hosting/mod.rs` tests (add a `mod tests` if the file has none):

```rust
#[test]
fn switch_to_replaced_ignores_whether_anyone_is_connected() {
    assert!(switch_to_replaced(true, false));
    assert!(!switch_to_replaced(false, false));
    assert!(!switch_to_replaced(true, true));
}
```

Replace `update_available_label_shows_idle_wait` in `src/gui/updates.rs` with:

```rust
    #[test]
    fn update_available_label_names_the_commit() {
        assert_eq!(update_available_label("abc1234"), "Update to abc1234");
    }
```

- [ ] **Step 2: Run the tests to verify they fail**

Run: `cargo test --release switch_to_replaced_ignores_whether_anyone_is_connected -- --nocapture`

Expected: FAIL, `switch_to_replaced` is not defined.

Run: `cargo test --release update_available_label_names_the_commit -- --nocapture`

Expected: FAIL. The old test name is gone, and the new one does not compile until the signature changes. If the old test still compiles, it fails on `"Updates when idle"`.

- [ ] **Step 3: Drop the idle gate**

In `src/hosting/mod.rs`:

```rust
/// Whether the supervisor should leave this process and start the program
/// file that replaced it. A live desktop session does not delay this.
/// `update_in_progress` is true while an install still holds `update.lock`.
pub(crate) fn switch_to_replaced(replaced: bool, update_in_progress: bool) -> bool {
    replaced && !update_in_progress
}
```

Linux `replaced_while_idle` becomes the following. Drop the `dir` parameter. The old body queried `State::Busy` on `dir.join("host.sock")`. Update the `tokio::select!` arm from `replaced_while_idle(&program, &dir)` to `replaced_program(&program)`.

```rust
async fn replaced_program(program: &Program) {
    loop {
        tokio::time::sleep(super::LOOK_EVERY).await;
        if super::switch_to_replaced(program.replaced(), crate::update::in_progress()) {
            return;
        }
    }
}
```

Windows, the function takes no `dir` today:

```rust
async fn replaced_program(program: &Program) {
    loop {
        tokio::time::sleep(super::LOOK_EVERY).await;
        if super::switch_to_replaced(program.replaced(), crate::update::in_progress()) {
            return;
        }
    }
}
```

Change the select arm from `replaced_while_idle(&program)` to `replaced_program(&program)`. Leave the `request("host", b'Q')` and the 5 s kill that follow it.

macOS has the same shape as Linux (`program` and `dir`, status over `host.sock`). Drop the status check and the `dir` parameter the same way. Update the comment on `supervise` that says it restarts once idle.

In `src/host/updates.rs`, delete the `&& !*shared.in_session.borrow()` and `&& !update::fullscreen_app()` conditions on the self-update spawn. Change the success log from `host will restart when idle` to:

```rust
                            log::info!(
                                "installed {} in the background; the host will restart",
                                update::short(&commit)
                            );
```

In `src/gui/updates.rs`:

```rust
fn update_available_label(summary: &str) -> String {
    format!("Update to {summary}")
}
```

In `watch_updates`, delete the `let idle = self.idle_for_update()` line and `self.update_watch.idle = idle`. Replace the "builds once nothing is connected" block with:

```rust
        if let Updates::Checked(Check::Available { commit, summary }, _) = &self.updates
            && !update::failed_before(commit)
        {
            let (commit, summary) = (commit.clone(), summary.clone());
            self.build_update(ctx, commit, summary);
            return;
        }
```

Delete `idle_for_update`. Delete the `idle` and `told_waiting` fields on `Watch`.

In `poll_updates`, the installed-restart check becomes:

```rust
        if matches!(self.updates, Updates::Installed(_)) {
            self.restart_for_update(ctx);
        }
```

That runs even when a session, transfer, backup, or full-screen program is up. `restart_for_update` already starts `cl restart`, which closes this window. Task 2 makes that close finish the children.

In `update_control`, delete the `waiting` branch. The available button always uses `update_available_label(summary)`. Hover text:

```rust
                let hover = if update::failed_before(commit) {
                    "An earlier build of this commit failed. Click to try again, which can take \
                     several minutes."
                        .to_owned()
                } else {
                    "Computer Link builds this by itself. Click to build it now, which can take \
                     several minutes. It restarts when the install finishes, and an open session \
                     reconnects."
                        .to_owned()
                };
```

Building hover text: `"Build progress is under Activity. Computer Link restarts when the build is done."`

Installed hover text stays honest: restarting ends the open sessions, and the viewer reconnects because the host close reason is `host stopped`. Count `open_sessions()` the way the button already does.

Rewrite the module doc at the top of `src/gui/updates.rs` so it no longer says builds and restarts wait for a session or a full-screen program. Fetches are unchanged.

Delete `update::fullscreen_app` (both the Windows body and the non-Windows stub) after `rg fullscreen_app` shows no callers. Delete the Windows-only imports that only that function used.

- [ ] **Step 4: Run the tests to verify they pass**

Run: `cargo test --release switch_to_replaced_ignores_whether_anyone_is_connected -- --nocapture`

Expected: PASS.

Run: `cargo test --release update_available_label_names_the_commit -- --nocapture`

Expected: PASS.

Run: `cargo test --release gui::updates:: -- --nocapture`

Expected: PASS. `gui/files` has a test that a running folder sync makes `idle_for_restart` false. That helper is unchanged. Run `cargo test --release idle_for_restart -- --nocapture` and expect PASS.

- [ ] **Step 5: Commit**

```bash
git add src/hosting/mod.rs src/hosting/linux.rs src/hosting/windows.rs src/hosting/macos.rs src/host/updates.rs src/gui/updates.rs src/update.rs
git commit -m "$(cat <<'EOF'
Restart onto an installed update without waiting for the PC to be idle.

EOF
)"
```

---

### Task 5: Docs match the new restart

**Files:**
- Modify: `README.md` (the "keeps itself current" bullets around lines 234-248, the **Check for updates** paragraph around lines 250-259, the other-computer paragraph around lines 293-302)
- Modify: `docs/design.md` (the update section around lines 944-1044, and the backup sentence at line 1400 that says `idle_for_update` counts a running backup as busy)

**Interfaces:**
- Consumes: behavior from Tasks 1-4
- Produces: user-facing and design text that describe an immediate build and restart

- [ ] **Step 1: Update the README**

Replace the two bullets that say a newer commit builds once nothing is connected, and that builds and the restart wait for a full-screen program or a connection, with:

```markdown
- A newer commit builds by itself as soon as it is known, at low priority so
  it doesn't take the CPU from a game. Cargo's progress shows under
  **Activity**. Then it installs, runs `cl config`, and restarts.
- The restart does not wait for a session to end or for a full-screen
  program to close. An open viewer reconnects while the host process
  swaps. The restarted launcher doesn't take focus (it stays minimized if
  it was).
```

In the **Check for updates** paragraph, delete the **Updates when idle** sentence and the sentence that says the launcher shows **Restart to update** and waits while a session is open. The button is **Update to** the new commit. A click builds now. The automatic path builds without a click. **Restart to update** remains only as the button shown if the automatic restart could not start.

Replace "A background host switches to the installed version when no desktop session is active" with "A background host switches to the installed version as soon as the new program file is in place."

Replace "and updates itself when idle" in the tailnet paragraph with "and updates itself without waiting for a session to end."

- [ ] **Step 2: Update the design doc**

In the launcher update section:

- The header button reads **Update to** that summary. There is no idle label.
- Delete the `idle_for_update` definition and the list of what it waited on.
- Automatic build starts as soon as `Check::Available` is known and `failed_before` is false.
- Restart starts as soon as the state is `Installed`. It closes the launcher through `cl restart`. Session children get `quit` on stdin and up to 2 s to send `bye`.
- The supervisor's `switch_to_replaced` is `Program::replaced && !update::in_progress()`. It does not read `State::Busy`. The managed host gets the existing stop (`SIGTERM` on Linux and macOS, control `Q` on Windows), drains workers for 3 s, relocks, and the process exits. The new supervisor starts with the same arguments.
- `install_for_host_auto` runs during a session. The log line is `the host will restart`.
- A viewer treats application close code 0 reason `host stopped` like a timeout and calls `begin_reconnect` (20 s).
- The backup sentence that says `idle_for_update` counts a running backup as busy: a backup does not delay the restart. Closing the launcher stops it. The next schedule runs it again because `last_ok` is written only after a run with no failures.

Leave the code-table row in the `src/gui/` line alone unless it names **Updates when idle**. If it does, change that phrase to **Update to**.

- [ ] **Step 3: Check the wording**

Run: `rg -n "Updates when idle|idle_for_update|replaced_while_idle|when idle|fullscreen_app" README.md docs/design.md src`

Expected: no matches in `src`. README and `docs/design.md` may mention idle only for QUIC's 20 s idle timeout, the preview idling while hidden, and `idle_for_restart` (the plain `cl` prompt). They must not say an update waits for the PC, a session, or a full-screen program.

- [ ] **Step 4: Commit**

```bash
git add README.md docs/design.md
git commit -m "$(cat <<'EOF'
Document that updates restart without waiting for an idle PC.

EOF
)"
```

---

### Task 6: Compile and test the whole change

**Files:**
- None new

- [ ] **Step 1: Format, lint, and test**

```bash
cargo fmt
cargo clippy --release --all-targets -- -D warnings
cargo test --release
```

Expected: fmt clean, clippy clean, tests pass. `drain_workers_returns_after_the_budget`, `quit_command_ends_the_session`, `host_stopped_reason_is_the_restart_close`, `switch_to_replaced_ignores_whether_anyone_is_connected`, and `update_available_label_names_the_commit` are in that run.

Do not start the installed host. Do not run `cl config` without `--check`.

- [ ] **Step 2: Commit only if fmt or clippy changed files**

```bash
git add -u
git commit -m "$(cat <<'EOF'
Format the shutdown and update restart changes.

EOF
)"
```

Skip the commit when `git status` is clean.

## Manual check (not a task, do this once on a dev build)

Use `./target/release/computer-link`, not the installed copy.

1. Start a desktop session to another machine. Close the viewer window. The host log should say `viewer closed the connection ("bye")` within about 2 s, not a timeout, and the desktop should lock again if it was locked before the session.
2. Close the launcher while a session is open. Same host log line. `ps` should not still show that `connect` process.
3. With a session open, install a new build (`cl update` from a terminal, or the header button). The host should restart without waiting for the session to end. The viewer log should say `host is restarting, reconnecting…` and then `connected to`. The launcher should come back on the new commit without a click on **Restart to update**.
