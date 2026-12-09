# Choose Monitor (Monitor Chooser migration)

## Goal

Move the entire [Monitor Chooser](https://github.com/Wong-Zhen-Yi/monitor-chooser) app into Computer Link: Windows display topology (enable/disable, resolution, refresh rate, presets, rollback timers, wake restore, tray cycling). Expose it in the launcher as **Choose Monitor**, sharing the existing Screen card with a toggle against the live preview. Retire the standalone Electron/C# app once parity lands on the user’s Windows hosts.

## Out of scope

- Replacing the connection-row **Monitor** combo (`monitor_picker` in `src/gui/view.rs`). Choose Monitor layout clicks write the same per-device capture preference; the combo stays as a synced control.
- Linux/macOS topology apply (no CCD equivalent). Those hosts report unsupported; capture listing stays as today.
- Shipping Electron or a C# helper beside `computer-link`.
- Deleting the monitor-chooser repo in this change set (document retirement; optional stub later).

## Product naming

| Surface | String |
|---|---|
| Launcher mode toggle | **Preview** / **Choose Monitor** |
| CLI | `cl monitors …` |
| Docs / README | Choose Monitor |
| Code module | `display_topology` (avoids colliding with `src/displays.rs`) |

## Architecture

```mermaid
flowchart TB
  subgraph launcher [Launcher Screen card]
    toggle[Preview_or_ChooseMonitor]
    preview[Live_JPEG_preview]
    chooseUI[Choose_Monitor_UI]
  end
  subgraph wire [QUIC Tailscale control]
    req[Request_Displays]
    rep[Reply_DisplayState]
  end
  subgraph winHost [Windows host]
    eng[display_topology]
    ccd[Win32_CCD]
    store[presets_JSON]
    bg[background_host_timers]
  end
  toggle -->|Preview| preview
  toggle -->|ChooseMonitor| chooseUI
  chooseUI --> req
  req --> eng
  eng --> rep
  eng --> ccd
  eng --> store
  bg --> eng
```

### Engine (Windows)

Port monitor-chooser’s CCD core into `src/display_topology/`:

- Sources of truth for behavior: `DisplayNative.cs`, `DisplayConfiguration.cs`, `DisplayLayout.cs`, `DisplayModes.cs`, `MonitorPresets.cs`, `DisplayChangeCountdown.cs`, `PresetWake.cs`, command surface in `NativeBridge.cs`.
- Commands: `state`, `status`, `refresh`, `selection`, `preset`, `savePreset`, `mode`, `keep`, `revert`, `restoreWake`.
- Safety invariants kept: at least one display on; 5s preset countdown; 15s manual rollback; stable device-path identities; native-resolution preference; gap closing; finish-or-cancel before another mutating command.
- Timers live in the Windows background host / managed host so countdowns finish or revert if the launcher closes.
- Unit tests use simulated configs (mirror `DisplayTests.cs`); never flip live displays in automated tests.

### Protocol

Append-only postcard variants in `src/proto.rs` (never reorder existing tags):

- `Request::Displays(DisplayCommand)` — Tailscale same-owner only for mutations (same peer gate as `Request::Power`).
- `Reply::DisplayState(DisplayState)` — panels, modes, selection, presets, active preset, pending countdown, status message.
- Probe capability extension after `HostDisplays` so the launcher knows the host supports Choose Monitor.

No LAN-ticket path for topology mutations.

### Launcher UI (Screen card)

Reuse the Screen card body in `src/gui/screen.rs` — the same `allocate_exact_size` well that holds the live preview. Do **not** add a separate power-style dialog.

**Header**

- Keep the Screen card title and device trailing label.
- Add a segmented control in the header (same widget pattern as Mode / Connect over): **Preview** | **Choose Monitor**.
- Mode is persisted per device in eframe storage (default **Preview**).

**Preview mode (unchanged behavior)**

- Live picture, status label, double-click / Enter to connect or take over.
- `follow_preview` runs as today.

**Choose Monitor mode**

- Paint the topology UI inside the same well: layout preview of connected panels, per-display on/off + resolution + Hz, presets list, Save current layout, Identify, Keep/Undo and Cancel countdown chrome matching Monitor Chooser’s rules.
- While this mode is active for the selected device, **stop the preview stream** (`preview = None` / do not call `follow_preview`) so unused JPEGs are not fetched. Switching back to Preview restarts preview.
- Remote Windows hosts: drive the UI over `Request::Displays` / `Reply::DisplayState`.
- Local Windows (this machine as host target when applicable): call the engine in-process or via the local host control path; same UI.
- Non-Windows or capability-missing hosts: show a short unsupported note in the well; toggle remains visible.

**Capture selection**

- Clicking a layout panel or chip under Choose Monitor sets the same per-device capture preference as the connection-row **Monitor** combo (`DisplayChoice` / `--monitor`).
- Virtual displays appear in that layout as tangible monitors (badged once the host probe lists them; pending panels until then). Windows hosts auto-extend after Add (#21) so pending should clear without a Display Settings accept.

### Tray, hotkey, wake, import

- Fold **Next preset** and preset menu into Computer Link’s existing Windows tray (`src/tray.rs`).
- Global **Ctrl+Shift+M** owned by the Windows background host when hosting.
- Wake/reconnect restore runs in the background host.
- One-time import: if `%LOCALAPPDATA%\Monitor Chooser\presets.xml` / `layout.xml` exist and Computer Link has no presets yet, import into the Computer Link data dir as JSON. Do not delete the old files.

### CLI

`cl monitors` subcommands (list / select / mode / preset / keep / revert), targeting this machine or a remote device name — parallel to `src/power.rs`.

## Delivery order

1. Rust CCD engine + simulated unit tests.
2. Local `cl monitors` + preset store + Monitor Chooser import.
3. Protocol + Screen-card **Preview / Choose Monitor** toggle UI.
4. Wake restore, tray presets, hotkey on Windows background host.
5. README + `docs/design.md`; document standalone app retirement.

## Verification

- Simulated unit tests for layout math, presets, countdown state machine.
- Manual smoke on a real multi-monitor Windows host (enable/disable, mode, preset, Keep/Undo, wake).
- Remote path: launcher on a second machine over Tailscale against that Windows host.
- Linux/macOS CI: unsupported path only.

## Assumptions

- Full Windows feature parity with Monitor Chooser is the goal.
- Remote reconfiguration from another launcher is in scope.
- The Screen-card toggle is the only launcher surface for Choose Monitor in v1.
