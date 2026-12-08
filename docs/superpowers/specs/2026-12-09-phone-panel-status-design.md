# Phone panel status (mobile UI)

## Goal

Grow the existing Tailscale browser power panel (`web/power/`, served by `cl
power-agent`) so a phone can see whether a computer is online, whether Computer
Link is hosting, whether a desktop session is busy, and light hardware readings
(CPU, GPU, memory, power)—without desktop streaming and without a native app.

Phase 2 (files or more remote actions) is deferred; leave room for later
endpoints on the same page and auth, and pick whatever fits cleanly after
status.

## Out of scope

- Desktop streaming to phones or tablets (still out of scope in `docs/design.md`)
- Native phone app
- Activity / busy-process list on the phone
- New remote actions beyond existing power (wake, sleep, restart, shut down)
- File send/receive on the phone

## Architecture

Stay inside the current browser panel. Pairing, session tokens, origin checks,
and power requests stay as they are. The relay that serves the page is the
status gateway: the browser never opens QUIC.

| Piece | Role |
| --- | --- |
| `GET /power/devices` | Device list; add Tailscale `online` |
| `GET /power/status?address=&port=` | Selected-computer Probe + one Load reading (new) |
| `POST /power/request` | Existing power actions |
| Browser | Poll status for the selection; render status + hardware above power |

Desktop streaming remains out of scope. No new postcard protocol variants: the
relay reuses existing `Request::Probe` and `Request::Load`.

## API and data flow

### Devices list

`GET /power/devices` (paired) keeps `address`, `name`, `relay`, `port` and adds:

- `online: bool` — from Tailscale status for that node

Offline computers stay listed so Wake still works.

### Selected status

`GET /power/status?address=&port=` (paired):

1. Confirm the address is on the same-owner device list (same rule as power).
2. Open a short-lived QUIC Probe to that host → hosting up / reachable, `busy`,
   name, OS, build commit when present.
3. If Probe succeeds, take **one** Load reading (`HostLoad` + `HostHardware`).
   Omit `HostActivity` for v1.
4. Return JSON shaped for the panel, for example:

```json
{
  "online": true,
  "reachable": true,
  "busy": false,
  "os": "linux",
  "commit": "abc1234",
  "load": { "cpu_percent": 12, "cpu_celsius": 45, "gpu_percent": 3, "gpu_celsius": 40 },
  "hardware": {
    "memory_used": 8589934592,
    "memory_total": 34359738368,
    "power_watts": 85.0,
    "power_note": "Whole PC · estimate"
  },
  "reason": null
}
```

When Probe fails, set `reachable` false, omit load/hardware, and set `reason`
to a stable value: `offline` (Tailscale offline; skip Probe), `unreachable`
(online but Probe failed), or `timeout` (Probe exceeded **5s**). The UI label
for online + failed Probe is **Not hosting** (Computer Link is not answering).

The JSON may carry extra `HostHardware` fields the host already sends; the
panel only renders CPU, GPU, memory, and power tiles.

### Browser loop

- On device change, and about every 2 seconds while a computer is selected and
  the tab is visible, fetch `/power/status`.
- Cancel or ignore stale responses when the selection changes.
- Pause polling while `document.visibilityState` is `hidden`; resume when visible.
- Power actions keep using `/power/request`.

### Relay as selected computer

When the selected device is the relay itself, answer status locally (hosting
state + local sample) without a network hop when practical.

## UI

Single narrow column on the existing page, above the power buttons:

1. **Status row** — Online / Offline from Tailscale; if online: Hosting
   (reachable) or Not hosting; if hosting: Idle or Busy.
2. **Hardware strip** — only when Load succeeds: CPU % + °C, GPU % + °C when
   present, memory used/total, power watts + short note. Missing sensors omit
   that tile.
3. **Stale/loading** — soft “Updating…” while a fetch is in flight; keep the
   last good reading briefly so the strip does not flicker every poll.
4. **Power block** — unchanged (Wake / Sleep / Restart / Shut down + connection
   settings).

No new routes or pages. Touch-sized controls as today.

## Errors and edge cases

| Case | Behavior |
| --- | --- |
| 401 on devices or status | Hide controls; show re-pair path (same as today) |
| Tailscale offline | Show Offline; skip Probe/Load; hide hardware; Wake still available when applicable |
| Online, Probe fails or times out (5s) | Online · Not hosting; no hardware; do not block agent power actions |
| Probe ok, Load fails | Show hosting/busy; hardware strip shows readings unavailable once, then retry next poll |
| Unknown address/port | 400; same ownership check as `/power/request` |
| Tab hidden | Pause 2s poll; resume on visible |
| Selection change | Ignore in-flight status for the previous computer |

## Testing

- Rust unit tests for status JSON shaping and ownership checks (reject other
  Tailscale nodes; map Probe/Load failures to documented reasons) without a
  live phone.
- CLI / agent tests where practical: paired `GET /power/devices` includes
  `online`; paired `/power/status` against the local relay returns reachable
  plus a load sample when the host is up.
- Manual on phone: pair → pick online host → status + hardware update; pick
  offline host → Offline, no strip; background the tab → polling stops;
  Sleep/Wake still work.
- Docs: README phone section and `docs/design.md` phone pairing notes for the
  new status endpoint and UI.

## Phase 2 (deferred)

After status ships, prefer whichever of files or extra remote actions fits
cleanly on the same panel and auth. Do not block v1 on that choice.
