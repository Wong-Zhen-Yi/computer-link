# Phone Panel Status Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Grow `web/power/` so a paired phone sees Tailscale online, hosting/busy, and light hardware for the selected computer via relay Probe + one Load reading.

**Architecture:** Extend `cl power-agent` HTTP: add `online` on `/power/devices`, add paired `GET /power/status?address=&port=` that probes then takes one Load over QUIC. Browser polls every 2s while visible. No new postcard variants.

**Tech Stack:** Rust (`src/phone.rs`, optional `src/phone/status.rs`), existing `client::probe` / `peer` / `proto::read_load`, vanilla `web/power/{index.html,app.css,app.js}`.

## Global Constraints

- Stay in the existing Tailscale browser panel; no native app; no desktop streaming.
- Reuse `Request::Probe` and `Request::Load`; omit `HostActivity` on the phone.
- Probe timeout **5s**; poll ~**2s**; pause when tab hidden.
- Same pairing/auth as `/power/devices` and `/power/request`.
- Platforms: same as power-agent today (Linux primary; Windows/macOS paths must compile).

---

### Task 1: Status response types and pure helpers

**Files:**
- Create: `src/phone/status.rs`
- Modify: `src/phone.rs` (add `mod status;`)

**Interfaces:**
- Produces: `ComputerStatus`, `StatusReason`, `status_offline()`, `status_from_probe(...)`, `parse_status_query(query) -> Result<(Ipv4Addr, u16)>`

- [ ] **Step 1: Add `src/phone/status.rs` with serializable status and unit tests**

```rust
//! Phone panel computer status JSON (selected-device Probe + Load).

use std::net::Ipv4Addr;
use std::num::NonZeroU16;

use anyhow::{bail, Result};
use serde::Serialize;

use crate::proto::{HostHardware, HostLoad};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum StatusReason {
    Offline,
    Unreachable,
    Timeout,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct ComputerStatus {
    pub online: bool,
    pub reachable: bool,
    pub busy: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub os: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub load: Option<HostLoad>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hardware: Option<HostHardwareView>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<StatusReason>,
}

/// Phone-facing hardware subset (extra host fields may exist later).
#[derive(Debug, Clone, Serialize)]
pub(crate) struct HostHardwareView {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_used: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub memory_total: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub power_watts: Option<f64>,
    #[serde(skip_serializing_if = "str::is_empty")]
    pub power_note: String,
}

impl HostHardwareView {
    pub fn from_host(h: &HostHardware) -> Self {
        Self {
            memory_used: h.memory_used,
            memory_total: h.memory_total,
            power_watts: h.power_watts,
            power_note: h.power_note.clone(),
        }
    }
}

pub(crate) fn status_offline() -> ComputerStatus {
    ComputerStatus {
        online: false,
        reachable: false,
        busy: false,
        os: None,
        commit: None,
        load: None,
        hardware: None,
        reason: Some(StatusReason::Offline),
    }
}

pub(crate) fn status_unreachable(online: bool, reason: StatusReason) -> ComputerStatus {
    ComputerStatus {
        online,
        reachable: false,
        busy: false,
        os: None,
        commit: None,
        load: None,
        hardware: None,
        reason: Some(reason),
    }
}

pub(crate) fn status_reachable(
    busy: bool,
    os: String,
    commit: Option<String>,
    load: Option<HostLoad>,
    hardware: Option<HostHardware>,
) -> ComputerStatus {
    ComputerStatus {
        online: true,
        reachable: true,
        busy,
        os: Some(os),
        commit,
        load,
        hardware: hardware.as_ref().map(HostHardwareView::from_host),
        reason: None,
    }
}

pub(crate) fn parse_status_query(query: Option<&str>) -> Result<(Ipv4Addr, NonZeroU16)> {
    let query = query.unwrap_or("");
    let mut address = None;
    let mut port = None;
    for pair in query.split('&') {
        let mut parts = pair.splitn(2, '=');
        let key = parts.next().unwrap_or("");
        let value = parts.next().unwrap_or("");
        match key {
            "address" => address = Some(value.parse::<Ipv4Addr>()?),
            "port" => {
                let p: u16 = value.parse()?;
                port = Some(NonZeroU16::new(p).ok_or_else(|| anyhow::anyhow!("port must be 1–65535"))?);
            }
            _ => {}
        }
    }
    let address = address.ok_or_else(|| anyhow::anyhow!("missing address"))?;
    let port = port.ok_or_else(|| anyhow::anyhow!("missing port"))?;
    Ok((address, port))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offline_status_serializes_reason() {
        let json = serde_json::to_value(status_offline()).unwrap();
        assert_eq!(json["online"], false);
        assert_eq!(json["reachable"], false);
        assert_eq!(json["reason"], "offline");
        assert!(json.get("load").is_none());
    }

    #[test]
    fn reachable_omits_reason_and_includes_load() {
        let status = status_reachable(
            true,
            "linux".into(),
            Some("abc".into()),
            Some(HostLoad {
                cpu_percent: Some(10),
                ..HostLoad::default()
            }),
            Some(HostHardware {
                memory_total: Some(8),
                power_note: "note".into(),
                ..HostHardware::default()
            }),
        );
        let json = serde_json::to_value(status).unwrap();
        assert_eq!(json["busy"], true);
        assert_eq!(json["load"]["cpu_percent"], 10);
        assert_eq!(json["hardware"]["power_note"], "note");
        assert!(json.get("reason").is_none());
    }

    #[test]
    fn parse_status_query_requires_address_and_port() {
        let (ip, port) = parse_status_query(Some("address=100.64.0.1&port=47820")).unwrap();
        assert_eq!(ip, "100.64.0.1".parse().unwrap());
        assert_eq!(port.get(), 47820);
        assert!(parse_status_query(Some("address=100.64.0.1")).is_err());
        assert!(parse_status_query(Some("port=47820")).is_err());
        assert!(parse_status_query(Some("address=100.64.0.1&port=0")).is_err());
    }
}
```

- [ ] **Step 2: Wire `mod status;` in `src/phone.rs`**

- [ ] **Step 3: Run unit tests**

Run: `cargo test --release phone::status -- --nocapture`  
Expected: PASS

- [ ] **Step 4: Commit**

```bash
git add src/phone/status.rs src/phone.rs
git commit -m "Add phone panel status JSON helpers."
```

---

### Task 2: Devices `online` + `/power/status` handler

**Files:**
- Modify: `src/phone.rs` (`Device`, `devices()`, `respond`, new `fetch_status`)
- Docs touch deferred to Task 4

**Interfaces:**
- Consumes: `status::{parse_status_query, status_offline, status_unreachable, status_reachable, StatusReason, ComputerStatus}`
- Produces: `Device.online`; `GET /power/status` JSON

- [ ] **Step 1: Add `online` to `Device` from Tailscale `node.online`**

In `devices()`, set `online: node.online` (relay uses `self_node` / host nodes as today).

- [ ] **Step 2: Implement `Site::computer_status`**

Logic:
1. Find device by address in `devices()`; else 400.
2. If `!device.online` → `status_offline()`.
3. Else `timeout(5s)` around:
   - `net::client()` + `client::probe(&endpoint, SocketAddr::new(device.address, port), None)`
   - On timeout → `status_unreachable(true, Timeout)`
   - On error → `status_unreachable(true, Unreachable)`
   - On ok: open Load via `peer::open_control_stream` + `Request::Load`, wait `Reply::Load`, `proto::read_load` once (nested timeouts still inside the 5s budget or separate short timeouts that overall respect 5s).
   - Build `status_reachable(info.busy, info.os, commit, load, hardware)` — if Load fails after Probe ok, still return reachable/busy with `load`/`hardware` omitted (no reason, or keep reachable true).

Use Tailscale-only dial (`client::open` / probe by address), not LAN tickets.

- [ ] **Step 3: Route `GET /power/status`**

Paired only. Parse query; on parse error → 400. Return JSON via existing `response(...)`.

- [ ] **Step 4: Unit test ownership mapping**

Add a test that an address not in the device list is rejected at the query/handler boundary (parse ok + find fails → BAD_REQUEST message). Prefer testing the find/mapping helper without binding TCP.

- [ ] **Step 5: `cargo test --release phone::` and `cargo check --release`**

- [ ] **Step 6: Commit**

```bash
git commit -m "Serve phone panel device online and status endpoints."
```

---

### Task 3: Browser UI

**Files:**
- Modify: `web/power/index.html`, `web/power/app.css`, `web/power/app.js`

- [ ] **Step 1: HTML — status + hardware blocks above actions**

Inside `#controls`, after the device `<select>`, before `.actions`:

```html
<p id="computer-status" class="computer-status" hidden></p>
<div id="hardware" class="hardware" hidden></div>
```

- [ ] **Step 2: CSS — status line + hardware tiles**

Flex wrap tiles; muted updating state; match existing dark theme tokens.

- [ ] **Step 3: JS — poll `/power/status`**

- On device change and every 2s while `!document.hidden` and controls visible.
- AbortController / generation counter to drop stale replies.
- `visibilitychange` starts/stops timer.
- Render status text: Offline | Online · Not hosting | Online · Hosting · Idle/Busy.
- Hardware tiles from `load` + `hardware`; keep last good while Updating….
- 401 → existing hide-controls path.

- [ ] **Step 4: Manual smoke if a relay is available; otherwise rely on unit tests**

- [ ] **Step 5: Commit**

```bash
git commit -m "Show hosting status and hardware on the phone power panel."
```

---

### Task 4: Docs

**Files:**
- Modify: `README.md` (Phone power controls)
- Modify: `docs/design.md` (Phone pairing section)

- [ ] **Step 1: Document status polling and fields in README + design.md**

- [ ] **Step 2: Commit**

```bash
git commit -m "Document phone panel status and hardware readings."
```

---

## Spec coverage

| Spec item | Task |
| --- | --- |
| devices `online` | 2 |
| `/power/status` Probe + one Load | 2 |
| Omit Activity | 2 |
| UI status + hardware + power unchanged | 3 |
| 2s poll, pause when hidden, stale ignore | 3 |
| Offline / unreachable / timeout / 401 / 400 | 2–3 |
| Docs | 4 |
| Phase 2 deferred | n/a |

## Execution

Inline execution in this session (user asked to implement).
