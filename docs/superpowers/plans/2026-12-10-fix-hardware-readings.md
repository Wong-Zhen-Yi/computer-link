# Fix hardware readings Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Show live hardware readings again while the selected computer is in a desktop session, without putting `nvidia-smi` and a full process walk on the stream every two seconds.

**Architecture:** `64a9312` stopped the launcher's load watcher unless the host was `AppState::Ready`. A Busy host still counts as "expecting" a reading, and `follow_load(None)` drops the watcher, so the column sits on "Waiting for the first reading…" for the whole session. The same `Ready` check also stops sampling a manual address, whose state is not `Ready`. Restore the watcher for every `can_share` target. On the host, keep the two-second file sample (CPU, memory, disks, network, power, temperatures) and, only while a desktop session holds the slot, reuse the last GPU list and Activity list for ten seconds.

**Tech Stack:** Rust 2024, egui launcher (`src/gui/view.rs`), host load feed (`src/load.rs` / `src/hardware.rs`), `cargo test`.

## Global Constraints

- Linux, Windows, and macOS keep the same user-facing behavior. GPU and process commands stay behind the existing platform modules.
- Append-only protocol: do not reorder or remove `Request` / `Reply` variants. This change does not touch `src/proto.rs`.
- A direct LAN session still needs a ticket or saved LAN key. Do not accept a load connection without one.
- Update `README.md` and `docs/design.md` in the same change as the behavior.
- Do not restart the installed background host. `cargo test` is enough; installing with `computer-link config` would offer a host restart.
- RAPL `energy_uj` is mode `0400` on this machine, so package power stays unread for a user-owned host. That is existing behavior. Do not add a udev rule or capability in this plan.

---

## Root cause

`src/gui/view.rs` currently does this:

```rust
let can_share = manual
    || (net.probe_port == Some(self.remote_port)
        && matches!(state, Some(AppState::Ready | AppState::Busy)));
let watched =
    can_share && !target.is_empty() && matches!(state, Some(AppState::Ready));
let reading = self.follow_load(ui.ctx(), watched.then_some(target.as_str()));
let expecting_hardware = !target.is_empty()
    && matches!(
        state,
        Some(AppState::Ready | AppState::Busy | AppState::Checking)
    );
```

Before `64a9312` the watcher was `can_share && !target.is_empty()`. The extra `Ready` match means:

- **Busy.** `can_share` is true, `watched` is false, `expecting_hardware` is true. `follow_load` clears `self.load`. The column shows "Waiting for the first reading from {target}." until the session ends. The host log on this computer is in a desktop session right now, which is the state that blanks the column.
- **Manual address.** `can_share` is true and `state` is `None`, so `watched` is false and `expecting_hardware` is false. The column says the computer isn't hosting.

The host still serves `Request::Load` during a session (`load::serve` does not look at the slot). The phone panel's one-shot load still works. Only the launcher stopped asking.

The morning commit skipped sampling so a stream would not share the host with `nvidia-smi` and a `/proc` walk every two seconds. Those two probes are the expensive part. `/proc/stat`, meminfo, sysfs temperatures, and network counters are not. Stretch only the expensive pair while `Shared::in_session` is true (set in `claim` and cleared in `BusyGuard::drop`).

## File structure

- `src/gui/view.rs` — decide when the column keeps a load stream. Pure helper plus the call site.
- `src/hardware.rs` — `Sampler` caches GPUs and processes; `set_session_active` is the host's signal.
- `src/host/mod.rs` — set that flag beside the existing `in_session` updates.
- `README.md`, `docs/design.md` — describe readings during a session and the slower GPU/Activity refresh.

---

### Task 1: Watch hardware for every shareable target

**Files:**
- Modify: `src/gui/view.rs` (the `watched` block around the hardware panel, and a `#[cfg(test)]` module if the file already has one; otherwise add the test next to other `view` unit tests)
- Test: `src/gui/view.rs`

**Interfaces:**
- Consumes: `can_share` and `target` already computed in `Gui::show`.
- Produces: `fn watch_hardware(can_share: bool, target: &str) -> bool`. True when the column should call `follow_load` with that target. Busy and a manual address are included because `can_share` is already true for both. An empty target is not.

- [ ] **Step 1: Write the failing test**

Add this test in `src/gui/view.rs` (the existing `#[cfg(test)]` module, or a new one at the bottom of the file):

```rust
#[test]
fn hardware_watch_follows_can_share_including_a_busy_session() {
    assert!(watch_hardware(true, "room-pc"));
    assert!(!watch_hardware(false, "room-pc"));
    assert!(!watch_hardware(true, ""));
}
```

- [ ] **Step 2: Run the test to verify it fails**

Run: `cargo test --release hardware_watch_follows_can_share_including_a_busy_session -- --exact`

Expected: FAIL compiling, `watch_hardware` is not defined.

- [ ] **Step 3: Implement the helper and use it**

Add next to the other free functions in `src/gui/view.rs`:

```rust
/// Keep the load stream while this target can take a desktop or file
/// connection. That includes Ready, Busy, and a manual address. An empty
/// selection does not.
fn watch_hardware(can_share: bool, target: &str) -> bool {
    can_share && !target.is_empty()
}
```

Replace the `watched` assignment in `Gui::show` with:

```rust
let watched = watch_hardware(can_share, &target);
let reading = self.follow_load(ui.ctx(), watched.then_some(target.as_str()));
```

Delete the comment that says sampling happens only while Ready. Leave `expecting_hardware` as it is: Ready, Busy, and Checking still mean "not here yet" rather than "isn't hosting".

- [ ] **Step 4: Run the test to verify it passes**

Run: `cargo test --release hardware_watch_follows_can_share_including_a_busy_session -- --exact`

Expected: PASS

- [ ] **Step 5: Commit**

```bash
git add src/gui/view.rs
git commit -m "$(cat <<'EOF'
Watch hardware readings during a desktop session.

The Ready-only gate left the column waiting for a reading that the launcher had stopped asking for, including on a manual address.

EOF
)"
```

---

### Task 2: Stretch GPU and Activity probes while a session holds the slot

**Files:**
- Modify: `src/hardware.rs` (`Sampler`, `sample`, new flag)
- Modify: `src/host/mod.rs` (`claim` and `BusyGuard::drop`)
- Test: `src/hardware.rs` `mod tests`

**Interfaces:**
- Consumes: nothing from Task 1. The launcher just starts asking again.
- Produces:
  - `pub(crate) fn set_session_active(active: bool)` in `src/hardware.rs`.
  - `const EXPENSIVE_EVERY: Duration = Duration::from_secs(10)` (private to `hardware.rs`).
  - `fn sample_paced(&mut self, stretch: bool) -> Snapshot`. `sample` calls it with `session_active()`.
  - `Sampler` gains `gpus_cache: Vec<Gpu>`, `gpus_at: Option<Instant>`, `processes_cache: Vec<HostProcess>`, `processes_at: Option<Instant>`.

- [ ] **Step 1: Write the failing test**

Add to `src/hardware.rs` `mod tests`:

```rust
#[test]
fn a_stretched_sample_reuses_gpus_and_processes() {
    let mut sampler = Sampler {
        nvidia: false,
        gpus_cache: vec![Gpu {
            name: "cached".into(),
            percent: Some(7),
            celsius: Some(40),
            memory_used: None,
            memory_total: None,
            watts: Some(12.0),
        }],
        gpus_at: Some(Instant::now()),
        processes_cache: vec![HostProcess {
            pid: 9,
            name: "cached-proc".into(),
            cpu_percent: Some(3),
            memory: 1024,
            own: false,
        }],
        processes_at: Some(Instant::now()),
        ..Sampler::default()
    };
    let snap = sampler.sample_paced(true);
    assert_eq!(snap.gpus.len(), 1);
    assert_eq!(snap.gpus[0].name, "cached");
    assert_eq!(snap.gpus[0].percent, Some(7));
    assert_eq!(snap.processes.len(), 1);
    assert_eq!(snap.processes[0].name, "cached-proc");

    sampler.gpus_at = Some(Instant::now() - Duration::from_secs(11));
    sampler.processes_at = Some(Instant::now() - Duration::from_secs(11));
    let fresh = sampler.sample_paced(true);
    assert!(
        fresh.gpus.iter().all(|gpu| gpu.name != "cached"),
        "a stretch window that has elapsed must sample GPUs again"
    );
    assert!(
        fresh.processes.iter().all(|row| row.name != "cached-proc"),
        "a stretch window that has elapsed must sample processes again"
    );
}
```

`HostProcess` is `crate::proto::HostProcess`. Import it in the test module if it is not already in scope (`use super::*` already sees `Gpu`; add `use crate::proto::HostProcess` inside `mod tests`).

- [ ] **Step 2: Run the test to verify it fails**

Run: `cargo test --release a_stretched_sample_reuses_gpus_and_processes -- --exact`

Expected: FAIL compiling, `sample_paced` / cache fields missing.

- [ ] **Step 3: Cache the expensive probes**

In `src/hardware.rs`, add:

```rust
use std::sync::atomic::{AtomicBool, Ordering};

/// How long a desktop session reuses the last GPU list and Activity list.
const EXPENSIVE_EVERY: Duration = Duration::from_secs(10);

static SESSION_ACTIVE: AtomicBool = AtomicBool::new(false);

/// The host sets this for the whole time a desktop session holds the slot.
pub(crate) fn set_session_active(active: bool) {
    SESSION_ACTIVE.store(active, Ordering::Relaxed);
}

fn session_active() -> bool {
    SESSION_ACTIVE.load(Ordering::Relaxed)
}
```

Extend `Sampler`:

```rust
pub(crate) struct Sampler {
    cpu: Option<CpuTimes>,
    net: Vec<(String, u64, u64)>,
    rapl: Vec<RaplSample>,
    nvidia: bool,
    at: Option<Instant>,
    cpu_sensor: Option<PathBuf>,
    activity: crate::activity::Tracker,
    gpus_cache: Vec<Gpu>,
    gpus_at: Option<Instant>,
    processes_cache: Vec<crate::proto::HostProcess>,
    processes_at: Option<Instant>,
}
```

`blank()` sets the four new fields to `Vec::new()` / `None`. `Default` stays `nvidia: true` plus `blank()`.

Change `sample` to:

```rust
pub(crate) fn sample(&mut self) -> Snapshot {
    self.sample_paced(session_active())
}

fn sample_paced(&mut self, stretch: bool) -> Snapshot {
    // existing body of sample, with the GPU and process lines replaced
}
```

Keep the CPU, network, RAPL, temperature, memory, drive, fan, uptime, and `combine_power` logic as it is. Replace only the GPU and process collection:

```rust
let gpus = self.gpus(stretch);
let gpu_watts = sum_watts(gpus.iter().filter_map(|gpu| gpu.watts));
// ... memory() unchanged ...
let processes = self.processes(stretch, memory_total);
```

```rust
fn gpus(&mut self, stretch: bool) -> Vec<Gpu> {
    if stretch && self.gpus_at.is_some_and(|then| then.elapsed() < EXPENSIVE_EVERY) {
        return self.gpus_cache.clone();
    }
    let gpus = gpus(&mut self.nvidia);
    self.gpus_cache.clone_from(&gpus);
    self.gpus_at = Some(Instant::now());
    gpus
}

fn processes(
    &mut self,
    stretch: bool,
    memory_total: Option<u64>,
) -> Vec<crate::proto::HostProcess> {
    if stretch
        && self
            .processes_at
            .is_some_and(|then| then.elapsed() < EXPENSIVE_EVERY)
    {
        return self.processes_cache.clone();
    }
    let processes = self.activity.sample(memory_total);
    self.processes_cache.clone_from(&processes);
    self.processes_at = Some(Instant::now());
    processes
}
```

`Snapshot.processes` uses that `processes` value.

Do not call `set_session_active` from tests. `sample()` in the existing live tests keeps `stretch == false` unless a parallel host test holds the slot flag. The new test calls `sample_paced(true)` so it does not touch the flag.

In `src/host/mod.rs`, beside the two `in_session` updates:

In `claim`, after `self.in_session.send_replace(true);`:

```rust
crate::hardware::set_session_active(true);
```

In `BusyGuard::drop`, after `shared.in_session.send_replace(false);`:

```rust
crate::hardware::set_session_active(false);
```

Only those two sites. A failed claim does not set the flag. A drop that does not own the slot returns before `send_replace(false)` and must not clear it either.

- [ ] **Step 4: Run the tests to verify they pass**

Run:

```bash
cargo test --release a_stretched_sample_reuses_gpus_and_processes -- --exact
cargo test --release hardware:: -- --test-threads=8
cargo test --release load:: -- --test-threads=8
```

Expected: PASS. `a_sample_reads_memory_and_then_cpu_usage` and `the_first_reading_after_a_short_wait_has_cpu_usage` still see CPU percent, because stretch is off.

- [ ] **Step 5: Commit**

```bash
git add src/hardware.rs src/host/mod.rs
git commit -m "$(cat <<'EOF'
Reuse GPU and process readings during a desktop session.

File-backed CPU, memory, disk, network, and power samples stay on the two-second load feed.

EOF
)"
```

---

### Task 3: Document readings during a session

**Files:**
- Modify: `README.md` (Hardware bullet, around the "pause while Busy" sentences)
- Modify: `docs/design.md` (the `src/load.rs` table row, and the hardware-dashboard paragraph)

**Interfaces:**
- Consumes: the behavior from Tasks 1 and 2.
- Produces: user-facing and design text that matches the code.

- [ ] **Step 1: Replace the README sentences**

In the **Hardware** bullet, replace:

```markdown
  selected computer while it is hosting and free for a new session. Live
  readings pause while that computer is Busy in a desktop session, so
  sampling does not compete with streaming. When sampling, it shows CPU
```

with:

```markdown
  selected computer while it is hosting, including during a desktop session.
  CPU, memory, disks, network, temperatures, and power still update about
  every two seconds. GPU details and the Activity list update about every
  ten seconds while a session is running, so `nvidia-smi` and a process
  walk do not land on every sample. It shows CPU
```

The following "usage, clock, load…" sentence stays, now attached to "It shows CPU".

- [ ] **Step 2: Replace the design table row and paragraph**

`src/load.rs` row, replace the parenthetical:

```markdown
| `src/load.rs` | The selected host's hardware (`Request::Load`, `LanLoad`): `HostLoad` plus a `HostHardware` extension and a `HostActivity` extension every two seconds while the launcher watches a Ready or Busy host. While a desktop session holds the slot, GPU and Activity values repeat for up to ten seconds; the other fields are measured every sample |
```

`src/hardware.rs` row, append to the existing sentence:

```markdown
`set_session_active` is set for the desktop slot; `Sampler` then reuses the last GPU and process lists for ten seconds.
```

In the dashboard paragraph, replace:

```markdown
While that computer is hosting and Ready (not mid-desktop-session
Busy), the same `Load` / `LanLoad` feed
```

with:

```markdown
While that computer is hosting, including when it is Busy in a desktop
session, the same `Load` / `LanLoad` feed
```

Add this sentence after the Activity description in that paragraph:

```markdown
During a desktop session the host repeats the GPU rows and the Activity list for up to ten seconds and still measures CPU, memory, disks, network, temperatures, and power on each sample.
```

- [ ] **Step 3: Check the words that described the pause are gone**

Run:

```bash
rg -n "pause while that computer is Busy|not mid-desktop-session|not while that host is Busy" README.md docs/design.md
```

Expected: no matches.

- [ ] **Step 4: Commit**

```bash
git add README.md docs/design.md
git commit -m "$(cat <<'EOF'
Document hardware readings during a desktop session.

EOF
)"
```

---

## Self-review

- Spec coverage: Busy column watches again (Task 1). Manual address watches again because it uses the same `can_share` gate (Task 1). Expensive probes stay off the two-second tick during a session (Task 2). Docs match (Task 3). Phone one-shot load is unchanged. Protocol is unchanged.
- Placeholder scan: each task has the test, the command, and the code.
- Type consistency: `watch_hardware(bool, &str) -> bool`, `set_session_active(bool)`, `sample_paced(&mut self, stretch: bool) -> Snapshot`, cache field names `gpus_cache` / `gpus_at` / `processes_cache` / `processes_at` used the same way in the test and the implementation.
- Out of scope: making `/sys/class/powercap/*/energy_uj` readable. Package watts stay absent until that file is readable; GPU watts still feed the wall estimate.

## Verification before calling it done

```bash
cargo test --release hardware:: load:: hardware_watch_follows -- --test-threads=8
cargo fmt --check
cargo clippy --release --all-targets -- -D warnings
```

Do not run `computer-link config` and do not restart the background host.
