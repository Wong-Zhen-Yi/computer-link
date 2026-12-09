# GUI launch and peer update reliability Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Fix peer auto-update abandon-on-failure, and add host-preferred GUI launch (`launch_app` + Windows `run_command` trampoline).

**Architecture:** Keep existing `Request::Update` / `propagate_updates` path; correct Done vs ProbeFailed. Append `Request::Launch` / `Reply::Launched` for host-side spawn; MCP prefers QUIC launch then SSH fallback.

**Tech Stack:** Rust, postcard protocol, Quinn/QUIC host, MCP stdio tools, OpenSSH fallback.

## Global Constraints

- Append new postcard enum variants only at the end of `Request` / `Reply`.
- Features must work on Windows, Linux, and macOS for host Launch; interactive SSH trampoline is Windows-focused with simple detach on Unix.
- Do not mix in unrelated phone-panel WIP; work only on this branch/worktree.
- Update `README.md` and `docs/design.md` with behavior changes.

---

### Task 1: Peer update retry on failure

**Files:**
- Modify: `src/host/updates.rs`
- Modify: `src/update.rs` (`install_for_host` lock wait)
- Test: `src/host/updates.rs` or `src/update.rs` unit tests

- [x] Add a unit test (or extend tracker tests) documenting that update *errors* must not call `finish_done` for the upstream.
- [x] Change `probe_and_update_peer` so `Err` from `request_update` returns `PeerUpdateResult::ProbeFailed`.
- [x] Change `install_for_host` to use `wait_for_lock` and error only if the lock stays busy after the wait.
- [x] Run `cargo test --lib host::updates` / update-related tests.
- [ ] Commit: `Retry peer updates after transient lock failures`

### Task 2: Protocol Launch variants

**Files:**
- Modify: `src/proto.rs`
- Test: existing proto round-trip tests in `src/proto.rs`

- [x] Append `Request::Launch { program, args }` and `Reply::Launched`.
- [x] Add postcard round-trip / discriminant tests mirroring `StopProcess`.
- [x] Run `cargo test --lib proto::`
- [ ] Commit: `Add Launch request for host-side GUI apps`

### Task 3: Host + client Launch

**Files:**
- Modify: `src/host/mod.rs`
- Create or modify: `src/host/launch.rs` (spawn helpers) if keeping `mod.rs` smaller
- Modify: `src/client.rs` (`request_launch`)
- Test: validation unit tests for program/args

- [x] Implement host handler: Tailscale peer only; validate; spawn detached; reply `Launched` or `Refused`.
- [x] Implement `client::request_launch(addr, program, args)`.
- [x] Unit-test validation (empty program refused, path with NUL refused).
- [ ] Commit: `Spawn GUI apps from the hosting process`

### Task 4: MCP `launch_app` + Windows `run_command` trampoline

**Files:**
- Modify: `src/mcp.rs`
- Modify: `src/mcp/ssh.rs`
- Create: `src/mcp/launch.rs` (prefer host, SSH fallback + trampoline shaping)
- Modify: skill/README MCP docs as needed

- [x] Add `launch_app` tool schema and dispatch.
- [x] Prefer probe+`request_launch`; on hosting failure, SSH fallback.
- [x] Windows interactive trampoline helper shared by `launch_app` fallback and `run_command` GUI detection.
- [x] Detect GUI-ish `run_command` on Windows and wrap.
- [x] Tests for trampoline wrapping / GUI detection.
- [ ] Commit: `Add launch_app MCP tool and Windows GUI SSH trampoline`

### Task 5: Docs

**Files:**
- Modify: `docs/design.md`
- Modify: `README.md`

- [x] Document peer retry behavior and Launch / `launch_app`.
- [ ] Commit: `Document GUI launch and peer update retries`
