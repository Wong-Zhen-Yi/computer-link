# Virtual GPU display (dummy monitors)

## Goal

Let a Computer Link host expose GPU-backed virtual monitors so remote gaming works with no HDMI/DP dummy plug. Manage them from Choose Monitor and `cl monitors virtual`.

## Limit

Hard cap: **at most four monitors total** on the host (physical + virtual). Virtual count is clamped to `4 − physical`. Add is refused when that total would exceed four.

## Approach

| Platform | Mechanism |
|---|---|
| Windows | Computer Link–owned IddCx driver (`windows/virtual-display/`, HWID `Root\ComputerLink_Idd`). Choose Monitor **Install driver** / **Add** builds or stages the package, elevates via UAC for pnputil/testsigning, and starts the device holder — no terminal. Control over `\\.\pipe\ComputerLinkVdd`. After apply, auto-extend via CCD (`SetDisplayConfig`). Do not use MikeTheTech or Parsec VDD. |
| Linux | Forced connector + custom EDID (NVIDIA xorg `ConnectedMonitor`/`CustomEDID` first; AMD/Intel DRM path next). Managed files under Computer Link’s data dir; system apply needs confirmation. No CCD auto-accept (session/Xorg restart may still be required). |
| macOS | Unsupported. |

## Protocol

Append-only:

- `Request::VirtualDisplay(VirtualDisplayCommand)`
- `Reply::VirtualDisplayState(VirtualDisplayState)`
- Probe extension after `HostDisplays`: `virtual_display: bool` capability

Commands: `Status`, `Install`, `SetCount { count }`, `SetMode { index, width, height, hz }`, `SetGpu { name }`.

Tailscale same-owner only.

## UI

Choose Monitor → **Virtual displays**: `virtual/max · physical (max 4 total)`, Add / Remove, GPU label. Active virtual displays also appear in the layout above as tangible monitors (selectable for capture once they show up in `HostDisplays`; pending panels beforehand). On Windows, apply auto-extends so pending should clear without a manual Display Settings accept. The connection-row Monitor combo stays in sync with layout clicks.

Related issue: [#21](https://github.com/Wong-Zhen-Yi/computer-link/issues/21).

## Related

- [Remote PC Without HDMI Dummy](t3-thread://v2/bfaa45ad-151b-4aa5-87f3-a20b70d07c0b/7adf054b-78ab-45b1-a1e3-f2662d46609d)
- [Choose Monitor design](2026-12-09-choose-monitor-design.md)
