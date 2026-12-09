# Choose Monitor Screen-card Toggle Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Add a Preview | Choose Monitor segmented control on the launcher Screen card that swaps the live preview well for the Choose Monitor UI and pauses the JPEG preview while Choose Monitor is showing.

**Architecture:** Persist a per-device `ScreenMode` on `Gui`. `screen_card` in `src/gui/screen.rs` owns the toggle and branches the card body. Choose Monitor paints into the same allocated well; topology mutations stay behind the later `display_topology` / protocol work and show a clear unsupported state until that lands.

**Tech Stack:** Rust, egui/eframe, existing `widgets::segmented` / `card_header`, `HostDisplays` from probes.

## Global Constraints

- UI strings: **Preview** and **Choose Monitor** (not “Monitor Chooser”).
- Do not merge with the capture-target Monitor combo in the connect row.
- Pause `follow_preview` while Choose Monitor is active for the selected device.
- Default mode is Preview; persist per device in eframe storage.
- Append-only protocol and Windows CCD engine are later plan tasks; this plan ships the Screen-card surface.

---

## File map

| File | Responsibility |
|---|---|
| `src/gui/screen.rs` | `ScreenMode`, toggle in header, preview vs Choose Monitor body |
| `src/gui.rs` | Persist `screen_modes: HashMap<String, ScreenMode>` |
| `src/gui/choose_monitor.rs` (new) | Choose Monitor well: layout from `HostDisplays`, controls chrome, unsupported note |
| Tests in `screen.rs` / `choose_monitor.rs` | Mode default, layout fit helpers |

---

### Task 1: ScreenMode + persistence

- [x] Add `ScreenMode { Preview, ChooseMonitor }` with serde/`as_arg` like `Route`.
- [x] Add `screen_modes: HashMap<String, String>` (or typed map) on `Gui`; load/save like `monitors`.
- [x] Helpers `screen_mode_for` / `set_screen_mode_for` keyed by device name.
- [x] Unit test: missing key → Preview.

### Task 2: Header toggle + pause preview

- [x] In `screen_card`, put `widgets::segmented` for Preview | Choose Monitor in the header (leading or beside status).
- [x] Only call `follow_preview` when mode is Preview and the device is shown; clear `self.preview` in Choose Monitor mode.
- [x] Keep double-click connect only in Preview mode.
- [x] Gui kitest or unit coverage that Choose Monitor does not start a preview for an empty/offline target (extend existing screen tests if present).

### Task 3: Choose Monitor well UI

- [x] New `src/gui/choose_monitor.rs` painted inside the same well rect/height.
- [x] Draw connected screens from `device.displays` in relative layout (scale to well).
- [x] Show per-screen name / WxH / primary.
- [x] Until topology protocol exists: controls (on/off, resolution, Hz, presets) visible but disabled with short copy that Choose Monitor needs a capable Windows host (or “coming soon” only if no device). Prefer capability-driven copy once a flag exists; for this task use HostDisplays presence + OS when known, else “Layout changes need a Windows Computer Link host with Choose Monitor support.”
- [x] Module `gui.rs` with `mod choose_monitor`.

### Task 4: Verify

- [x] `cargo fmt` and `cargo test --release` for touched unit tests / linux_cli unaffected.
- [x] `cargo clippy --release --all-targets` clean for new code.
- [x] Update README briefly: Screen card Preview | Choose Monitor toggle (topology apply still Windows/follow-on).
