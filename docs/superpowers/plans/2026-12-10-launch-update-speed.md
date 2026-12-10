# Faster launch and update builds

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** A plain `cl` that is already current opens after the GitHub check, and a later update rebuilds only what changed instead of a full non-incremental release compile at idle priority on Windows.

**Architecture:** `update::on_launch` still fetches `origin/master` and still installs a newer commit. Interactive `config::run` runs only in the process an install just started (`COMPUTER_LINK_UPDATED_FROM`). Update builds use a Cargo profile that inherits `release`, turns incremental compilation on, and emits no debug info. The launcher and remote-update builds on Windows use below-normal priority so they yield to a game and still run while the desktop is in use. Linux stays at nice 10.

**Tech Stack:** Rust 2024, Cargo custom profiles, the existing `update` module tests. No protocol change.

## Global Constraints

- Linux, Windows, and macOS stay in one binary. Platform-only code stays behind `cfg`.
- Postcard encodes `Request` and `Reply` by index. Do not add, reorder, or remove variants.
- Do not restart the installed background host. Tests must not run `cl config` without `--check`.
- LAN sessions still require a ticket or a saved LAN key.
- Updates still build the fetched commit locally with `--locked` in `target/update/src` and `CARGO_TARGET_DIR=target/update/build`. Do not download a prebuilt binary.
- The user's checkout still receives only the fetch. Do not check out `master` in the working tree.
- `build()` still deletes this package's artifacts and builds a second time when `computer-link --version` does not name the commit. Do not remove that guard.
- Linux launcher and remote-update builds stay at `setpriority(..., 10)`.
- A commit named in `update.json` as failed still waits for `cl update` or a click (`Plan::FailedBefore` on `Mode::Launch`).
- The first setup of a manual build stays `cl config`, as the README Build section already says. This plan does not add a new "have we ever been set up" probe.

## Out of scope

- Splitting `computer-link` into crates, `mold` / `lld`, or `sccache`.
- The desktop-session encoder `START_BUDGET` in `src/host/mod.rs`.
- Skipping the interactive setup that runs after an update relaunch. `reconfigure` cannot ask before system changes, so that one `config::run` stays.

## What is slow today

| Path | What it does | Why that loses |
|---|---|---|
| `update::on_launch` | After the fetch, always runs interactive `config::run`, including when the build is already current | GStreamer init, Tailscale, firewall, Chrome, and MCP registration run before the window opens |
| `run_cargo_build` | `cargo build --release --locked` | Cargo's release profile has `incremental = false`. Unchanged dependencies are cached; the `computer-link` crate is rebuilt from scratch on every commit |
| `[profile.release]` | `debug = 1` | Line tables make that rebuild and the link heavier. A manual `cargo build --release` should keep them |
| `low_priority` on Windows | `IDLE_PRIORITY_CLASS` (`0x40`) | The build runs only when the system is idle, so ordinary desktop use stretches it toward the 30-minute remote timeout |

The binary that contains this change is itself built by today's updater with `--release`. The faster profile applies to the next update after that binary is installed, because that build checks out a tree which contains `[profile.release-update]`. The first build into `target/update/build/release-update/` compiles dependencies from scratch. Later commits reuse that directory.

---

### Task 1: Skip interactive setup when nothing was installed

**Files:**
- Modify: `src/update.rs` (`on_launch` around lines 148-201, tests in `mod tests`)
- Modify: `README.md` (Updates, the sample transcript around lines 192-221 and step 5)
- Modify: `docs/design.md` (Updates, step 6 around lines 938-942, and the sentence in step 5 that the new process skips the update check)

**Interfaces:**
- Consumes: `UPDATED_ENV` (`COMPUTER_LINK_UPDATED_FROM`), `config::run`, `update(Mode::Launch, false)`
- Produces: `fn setup_after_update(updated_from: Option<&str>) -> bool`. True only when `updated_from` is `Some`. `on_launch` calls `config::run` only when this returns true.

An already-current `cl`, an ahead build, a commit that failed before, a fetch error, and a missing git checkout open the launcher without setup. The process started by `update::relaunch` still runs setup, because `relaunch` sets `COMPUTER_LINK_UPDATED_FROM`. `cl config` is unchanged.

- [ ] **Step 1: Write the failing test**

Add this inside `src/update.rs` `mod tests`:

```rust
#[test]
fn setup_runs_only_after_an_update_relaunch() {
    assert!(!setup_after_update(None));
    assert!(setup_after_update(Some("274eecc641775ce8439a99d0d543eb963f1500fb")));
}
```

- [ ] **Step 2: Run the test to verify it fails**

Run: `cargo test --release setup_runs_only_after_an_update_relaunch -- --nocapture`

Expected: FAIL, `setup_after_update` is not defined.

- [ ] **Step 3: Gate setup on the update relaunch**

In `src/update.rs`, replace `on_launch` and add the helper next to it:

```rust
/// Whether a plain `cl` should run interactive setup before the launcher.
///
/// Only the process an install just started does. Per-user files were
/// already refreshed without prompts (`reconfigure`); this pass can still
/// offer system changes. A launch that installed nothing only checks GitHub.
fn setup_after_update(updated_from: Option<&str>) -> bool {
    updated_from.is_some()
}

/// Runs before a plain `cl` opens the launcher: updates Computer Link, then
/// runs interactive setup when this process was started by that update.
/// Returns the new program to start instead of opening the launcher here,
/// after an update was installed.
///
/// Does nothing without a terminal or with `COMPUTER_LINK_SKIP_CHECKS` set. It
/// also runs when a launcher is already open, since `cl` restarts it after.
pub fn on_launch() -> Option<PathBuf> {
    if skip_requested() || !(io::stdin().is_terminal() && io::stdout().is_terminal()) {
        return None;
    }
    let updated_from = std::env::var(UPDATED_ENV).ok();
    match &updated_from {
        Some(from) => line(
            Mark::Ready,
            NAME,
            format!(
                "updated from {} to {}",
                short(from),
                short(COMMIT.unwrap_or("an unknown commit"))
            ),
        ),
        None => {
            println!(
                "Checking for updates. To skip that, run `cl --skip-checks` \
                 or set {SKIP_ENV}=1."
            );
            match update(Mode::Launch, false) {
                Ok(Some(exe)) => return Some(exe),
                Ok(None) => {}
                Err(e) => {
                    line(Mark::Warning, NAME, format!("{e:#}"));
                    println!("       Opening the version you have.");
                }
            }
        }
    }
    if setup_after_update(updated_from.as_deref()) {
        match tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
        {
            Ok(runtime) => {
                let options = crate::config::Options {
                    check_only: false,
                    yes: false,
                    keep_host: false,
                    #[cfg(any(target_os = "linux", target_os = "macos"))]
                    chrome_user_data_dir: None,
                };
                if let Err(e) = runtime.block_on(crate::config::run(options)) {
                    log::warn!("Computer Link setup: {e:#}");
                }
            }
            Err(e) => log::warn!("could not start setup: {e}"),
        }
    }
    None
}
```

- [ ] **Step 4: Run the test to verify it passes**

Run: `cargo test --release setup_runs_only_after_an_update_relaunch -- --nocapture`

Expected: PASS.

- [ ] **Step 5: Update the user-facing and design docs**

In `README.md`, replace the sample transcript and the sentence that says setup runs when no update was installed.

Replace:

```markdown
Checking for updates before setup. To skip both, run `cl --skip-checks` or set COMPUTER_LINK_SKIP_CHECKS=1.
[    ] Update             2 new commits on origin/master (8ec327c to b3994d5). Building it
[ ok ] Update             installed b3994d5 at C:\...\target\release\computer-link.exe
[ ok ] Update             updated from 8ec327c to b3994d5
Setting up Computer Link on this computer.
```

with:

```markdown
Checking for updates. To skip that, run `cl --skip-checks` or set COMPUTER_LINK_SKIP_CHECKS=1.
[ ok ] Update             up to date (8ec327c)
```

When `origin/master` is ahead, the same command builds and installs, then the new process prints `updated from …` and runs setup (`Setting up Computer Link on this computer.`). A launch that is already current stops after the `up to date` line and opens the launcher.

Replace step 5 of the numbered update list (the paragraph that begins "It runs the same interactive setup as `cl config`, including when no update was installed.") with:

```markdown
5. After an install, the new process runs the same interactive setup as `cl config`. Setup asks before system changes. The non-interactive `cl config` from step 4 has already refreshed Computer Link's own files. A launch that is already current, ahead of GitHub, or unable to update does not run setup; run `cl config` yourself when you want that. The launcher opens or restarts even if setup reports a problem.
```

In `docs/design.md`, replace step 6 of the plain-`cl` list with:

```markdown
6. Run `config::run` only when `COMPUTER_LINK_UPDATED_FROM` is set, with the same interactive defaults as `cl config`. That is the process `relaunch` started after an install. A check that installs nothing (already current, ahead, failed before, fetch error, or updates unavailable) opens the launcher without setup. Report setup errors, then open the launcher detached from the terminal, or restart the open one if it is idle (above). On Windows the waiting old process exits as soon as the launcher is ready.
```

In the same list, step 5 already says the new process skips the update check. Leave that sentence. It still skips the fetch; it does not skip setup.

- [ ] **Step 6: Commit**

```bash
git add src/update.rs README.md docs/design.md
git commit -m "$(cat <<'EOF'
Skip setup on launch when no update was installed.

A current cl was waiting on the full interactive config before the window opened. Setup still runs in the process an install just started.
EOF
)"
```

---

### Task 2: Build updates with an incremental profile

**Files:**
- Modify: `Cargo.toml` (`[profile.release]` at the end of the file)
- Modify: `src/update.rs` (`wipe_program_artifacts` around lines 1187-1205, `run_cargo_build` around lines 1207-1234, the first-build note in `update` around lines 547-553, tests in `mod tests`)
- Modify: `README.md` (Updates step 2, the sentence "The first build takes several minutes and later ones are incremental.")
- Modify: `docs/design.md` (Updates step 3, the `cargo build --locked` sentence around lines 915-926)

**Interfaces:**
- Consumes: `run_cargo_build`, `wipe_program_artifacts`, cargo JSON `executable` (the artifact path already comes from cargo, so a different profile directory needs no parser change)
- Produces: `const UPDATE_PROFILE: &str = "release-update"` and `fn cargo_build_args() -> [&'static str; 7]`. `run_cargo_build` passes `cargo_build_args()` to `Command::args`. `wipe_program_artifacts` deletes artifacts under `target.join(UPDATE_PROFILE)`, not `target.join("release")`.

`[profile.release]` stays `debug = 1` so a manual `cargo build --release` still has line tables. The updater does not pass `--release`.

Do not run `cl update` against GitHub as the test. The installed binary keeps using `--release` until this commit is what it runs, and `origin/master` does not contain this profile until then.

- [ ] **Step 1: Write the failing test**

Add this inside `src/update.rs` `mod tests`:

```rust
#[test]
fn update_builds_use_the_incremental_profile() {
    let args = cargo_build_args();
    assert_eq!(args[0], "build");
    assert_eq!(args[1], "--profile");
    assert_eq!(args[2], UPDATE_PROFILE);
    assert_eq!(UPDATE_PROFILE, "release-update");
    assert!(!args.contains(&"--release"));
    assert!(args.contains(&"--locked"));
    let toml = include_str!("../Cargo.toml");
    let profile = toml
        .split("[profile.release-update]")
        .nth(1)
        .expect("Cargo.toml defines [profile.release-update]");
    let body = profile.split("\n[").next().unwrap();
    assert!(body.contains("inherits = \"release\""));
    assert!(body.contains("incremental = true"));
    assert!(body.contains("debug = false"));
}
```

- [ ] **Step 2: Run the test to verify it fails**

Run: `cargo test --release update_builds_use_the_incremental_profile -- --nocapture`

Expected: FAIL, `cargo_build_args` is not defined, or the Cargo.toml split finds no profile.

- [ ] **Step 3: Add the profile and point the updater at it**

At the end of `Cargo.toml`, after the existing release profile:

```toml
[profile.release]
debug = 1

# Updater builds. Incremental so a one-commit update does not recompile the
# whole crate. No debug info, unlike a manual `cargo build --release`.
[profile.release-update]
inherits = "release"
incremental = true
debug = false
```

If `[profile.release]` is already present, do not duplicate it. Add only `[profile.release-update]` and its comment.

In `src/update.rs`, next to `run_cargo_build`:

```rust
/// Cargo profile for update builds. Defined in `Cargo.toml`. Artifacts land
/// in `CARGO_TARGET_DIR/release-update`, not `release`.
const UPDATE_PROFILE: &str = "release-update";

fn cargo_build_args() -> [&'static str; 7] {
    [
        "build",
        "--profile",
        UPDATE_PROFILE,
        "--locked",
        "--bin",
        crate::PROGRAM,
        "--message-format=json-render-diagnostics",
    ]
}
```

In `run_cargo_build`, replace the `.args([...])` array with:

```rust
    command
        .args(cargo_build_args())
        .current_dir(src)
        .env("CARGO_TARGET_DIR", target)
        .stdin(Stdio::null());
```

Keep the low-priority branch, the macOS `PATH` edit, and the rest of the function.

In `wipe_program_artifacts`, replace `let release = target.join("release");` with:

```rust
    let release = target.join(UPDATE_PROFILE);
```

The parameter is still the `CARGO_TARGET_DIR` (`target/update/build`). The wipe then hits `target/update/build/release-update`.

In `update`, replace the first-build note:

```rust
    let root = source.repo.join("target").join("update");
    if !root.join("build").join(UPDATE_PROFILE).exists() {
        println!(
            "       The first build with this profile, in {}, compiles dependencies \
             from scratch and takes several minutes. Later builds reuse them.",
            root.display()
        );
    }
```

- [ ] **Step 4: Run the test to verify it passes**

Run: `cargo test --release update_builds_use_the_incremental_profile -- --nocapture`

Expected: PASS.

- [ ] **Step 5: Update the docs**

In `README.md` step 2, replace the sentence "The first build takes several minutes and later ones are incremental." with:

```markdown
   It builds with Cargo profile `release-update` (incremental, no debug info) into `target/update/build/release-update`. The first build into that folder compiles dependencies from scratch and takes several minutes. A later commit recompiles what changed. A manual `cargo build --release` is unchanged and still includes line numbers.
```

In `docs/design.md` step 3, replace the opening clause `Build the commit with `cargo build --locked`` with:

```markdown
3. Build the commit with `cargo build --profile release-update --locked` in a detached worktree,
```

Leave the rest of that step, including the version-mismatch second build. Add one sentence after the freshness-check sentence:

```markdown
   `release-update` inherits `release`, enables incremental compilation, and sets `debug = false`. The installed program's path comes from cargo's JSON `executable` field, under `target/update/build/release-update`. The first build there compiles dependencies from scratch.
```

- [ ] **Step 6: Commit**

```bash
git add Cargo.toml src/update.rs README.md docs/design.md
git commit -m "$(cat <<'EOF'
Build updates with an incremental Cargo profile.

Release builds recompiled the whole crate on every commit. The updater now uses release-update so a later commit reuses the previous units.
EOF
)"
```

---

### Task 3: Windows update builds yield without going idle

**Files:**
- Modify: `src/update.rs` (`low_priority` around lines 1430-1455, tests in `mod tests`)
- Modify: `docs/design.md` (the launcher bullet that names `IDLE_PRIORITY_CLASS`, around lines 984-986)
- Modify: `README.md` only if it names idle priority. It currently says "at low priority" without the Windows class. Leave that sentence.

**Interfaces:**
- Consumes: `low_priority`, called from `run_cargo_build` when `output` is `Output::Lines` (launcher progress and the host's remote-update log lines)
- Produces: `#[cfg(windows)] const UPDATE_PRIORITY_CLASS: u32 = 0x0000_4000` (`BELOW_NORMAL_PRIORITY_CLASS`). `low_priority` passes `UPDATE_PRIORITY_CLASS | crate::CREATE_NO_WINDOW` to `creation_flags`.

Terminal `cl` and `cl update` pass `Output::Terminal` and do not call `low_priority`. Their priority stays normal. Linux `pre_exec` stays `setpriority(PRIO_PROCESS, 0, 10)`.

- [ ] **Step 1: Write the failing test**

Add this inside `src/update.rs` `mod tests`:

```rust
#[cfg(windows)]
#[test]
fn launcher_builds_are_below_normal_not_idle() {
    assert_eq!(UPDATE_PRIORITY_CLASS, 0x0000_4000);
    assert_ne!(UPDATE_PRIORITY_CLASS, 0x0000_0040);
}
```

- [ ] **Step 2: Run the test to verify it fails**

Run: `cargo test --release launcher_builds_are_below_normal_not_idle -- --nocapture`

On Windows, expected: FAIL, `UPDATE_PRIORITY_CLASS` is not defined.

On Linux and macOS the test is cfg-gated, so this command reports "0 tests". That is the expected result there. The Windows assertion is still required in the file.

- [ ] **Step 3: Use below-normal priority on Windows**

Replace the Windows arm of `low_priority` with:

```rust
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        // Below normal, which the compilers cargo starts inherit. Idle
        // priority only runs when the system is idle, so a browser stalls
        // the update. Below normal still loses to a game.
        // creation_flags replaces the flags, so this includes hide_console's.
        command.creation_flags(UPDATE_PRIORITY_CLASS | crate::CREATE_NO_WINDOW);
    }
```

Add the constant next to `low_priority`, outside the function:

```rust
/// `BELOW_NORMAL_PRIORITY_CLASS`. Not `IDLE_PRIORITY_CLASS` (`0x40`).
#[cfg(windows)]
const UPDATE_PRIORITY_CLASS: u32 = 0x0000_4000;
```

Leave the Unix `pre_exec` block and its nice value of 10 as they are. Leave the final `#[cfg(not(any(unix, windows)))]` arm as it is.

- [ ] **Step 4: Run the tests**

Run: `cargo test --release launcher_builds_are_below_normal_not_idle setup_runs_only_after_an_update_relaunch update_builds_use_the_incremental_profile -- --nocapture`

Expected: the two un-gated tests PASS. The Windows test PASSes on Windows and is not run elsewhere.

- [ ] **Step 5: Update the design doc**

In `docs/design.md`, in the launcher auto-update list, replace the priority sentence:

```markdown
   priority (`setpriority` on Linux, `IDLE_PRIORITY_CLASS` on Windows, which
   cargo's compilers inherit), so a game started mid-build keeps the CPU.
```

with:

```markdown
   priority (`setpriority` 10 on Linux, `BELOW_NORMAL_PRIORITY_CLASS` on Windows, which
   cargo's compilers inherit), so a game started mid-build keeps the CPU. Windows does not use idle priority, which would pause the build whenever the desktop is busy.
```

- [ ] **Step 6: Commit**

```bash
git add src/update.rs docs/design.md
git commit -m "$(cat <<'EOF'
Run Windows update builds below normal priority.

Idle priority stalled launcher and remote updates whenever the desktop was in use. Below normal still yields to a game.
EOF
)"
```

---

## Self-review

- Spec coverage: setup skip is Task 1. Incremental profile and the separate artifact directory are Task 2. Windows priority is Task 3. The second-build guard, Linux nice, `--locked`, and the private worktree stay put, as the constraints require.
- The profile name `release-update` is the same in `Cargo.toml`, `UPDATE_PROFILE`, `cargo_build_args`, `wipe_program_artifacts`, and both docs.
- `setup_after_update` is the only new predicate, and `on_launch` is the only caller.
- A missing `[profile.release-update]` in an older fetched commit cannot happen for builds this binary performs: it builds the commit it checked out, and that commit is a descendant of the one that added the profile. The unit test locks the profile text to the binary's source tree.
