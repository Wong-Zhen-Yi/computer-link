# Virtual displays in Arrange on host cards

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Show each GPU virtual display as a card in the Choose Monitor **Arrange on host** list, with the same on/off, resolution, and refresh controls as a real monitor.

**Architecture:** A pure function turns the existing layout panels and topology rows into one card list. Physical rows keep today's `display_card`. Virtual rows use the same frame and mode combos, but resolution and refresh go through `VirtualDisplayCommand::SetMode`, and Remove stays a tail-only `SetCount` because the protocol cannot delete a middle virtual display. The separate **Virtual displays** section goes away. Add and Install driver sit under that same card list.

**Tech Stack:** Rust, egui, existing `DisplayCommand` / `VirtualDisplayCommand` (no new protocol variants).

## Global Constraints

- At most four monitors total on one host (physical + virtual). `virtual_display::TOTAL_MAX` is `4`.
- Postcard encodes enum variants by index. Do not add, remove, or reorder `Request`, `Reply`, `DisplayCommand`, or `VirtualDisplayCommand` variants.
- Windows and Linux hosts can create virtual displays. macOS cannot. A host whose probe says `virtual_display: false` gets one amber line and no Add button.
- On/off, drag-to-arrange, resolution, and refresh for real monitors stay on `DisplayCommand` (`Selection`, `Arrange`, `Mode`) with the existing 15s Keep/Undo countdown.
- Remove only drops the highest virtual index (`SetCount { count: count - 1 }`). Do not invent a remove-by-index command.
- Phone Monitors (`web/power/`) and `cl monitors virtual` stay as they are.
- Do not restart the installed background host.

---

## File map

| File | Responsibility |
|---|---|
| `src/gui/choose_monitor.rs` | Card list, virtual card paint, mode combo helper, tests |
| `docs/superpowers/specs/2026-12-09-virtual-gpu-display-design.md` | UI paragraph: cards, not a separate section |
| `README.md` | Choose Monitor paragraph: virtual displays are Arrange on host cards |
| `docs/design.md` | One clause in the `src/gui/` row |

No new modules. No protocol or driver changes.

---

### Task 1: Card list from layout + topology

**Files:**
- Modify: `src/gui/choose_monitor.rs` (next to `compose_monitors`, around the `LayoutMonitor` tests)
- Test: `src/gui/choose_monitor.rs` (`mod tests`)

**Interfaces:**
- Consumes: `LayoutMonitor`, `TopologyMonitor` (already in this file / `display_topology`)
- Produces:
  - `enum ArrangeCard { Physical(TopologyMonitor), Virtual { layout: LayoutMonitor, topology: Option<TopologyMonitor>, index: u8, can_remove: bool } }`
  - `fn arrange_cards(layout: &[LayoutMonitor], topology: &[TopologyMonitor]) -> Vec<ArrangeCard>`

Physical cards stay in topology order, including screens that are off. A virtual layout panel that matches a topology row (path, then capture name, then active geometry) replaces that physical card in the same slot. Pending virtual panels (no topology match) are appended after the topology cards. `index` is `virtual_number - 1` (the `SetMode` index). `can_remove` is true only for the virtual card with the greatest index.

When `topology` is empty, emit one card per layout panel in layout order. Physical panels become synthesized `TopologyMonitor` values (path = layout path or label, capture name, label, active, geometry). That is the fallback `panel_rows` already uses when the host has not reported topology.

- [ ] **Step 1: Write the failing test**

Add this test in `mod tests` in `src/gui/choose_monitor.rs`. Use the existing `TopologyMonitor` field list from `compose_uses_topology_paths_when_present` (around line 1990). Helper below is local to the test module.

```rust
fn layout_panel(
    path: Option<&str>,
    capture: Option<&str>,
    label: &str,
    x: i32,
    virtual_number: Option<u8>,
) -> LayoutMonitor {
    LayoutMonitor {
        path: path.map(str::to_owned),
        capture_name: capture.map(str::to_owned),
        label: label.to_owned(),
        x,
        y: 0,
        width: 1920,
        height: 1080,
        primary: virtual_number.is_none() && x == 0,
        is_virtual: virtual_number.is_some(),
        virtual_number,
        layout_number: virtual_number.map(|n| n as u32).unwrap_or(1),
    }
}

fn topo(path: &str, capture: &str, label: &str, x: i32, active: bool) -> TopologyMonitor {
    TopologyMonitor {
        path: path.into(),
        capture_name: capture.into(),
        label: label.into(),
        connection: "DP".into(),
        number: 1,
        active,
        primary: x == 0,
        x,
        y: 0,
        width: 1920,
        height: 1080,
        hz: 60,
        native_width: 1920,
        native_height: 1080,
        modes: Vec::new(),
    }
}

#[test]
fn arrange_cards_puts_virtuals_in_the_monitor_list() {
    let layout = vec![
        layout_panel(Some(r"\\?\A"), Some(r"\\.\DISPLAY1"), "Left", 0, None),
        layout_panel(Some(r"\\?\V"), Some(r"\\.\DISPLAY2"), "Virtual 1", 1920, Some(1)),
        layout_panel(None, None, "Virtual 2", 3840, Some(2)),
    ];
    let topology = vec![
        topo(r"\\?\A", r"\\.\DISPLAY1", "Left", 0, true),
        topo(r"\\?\OFF", r"\\.\DISPLAY9", "Shelf", 0, false),
        topo(r"\\?\V", r"\\.\DISPLAY2", "DELL", 1920, true),
    ];
    let cards = arrange_cards(&layout, &topology);
    assert_eq!(cards.len(), 4);
    assert!(matches!(&cards[0], ArrangeCard::Physical(m) if m.path == r"\\?\A"));
    assert!(matches!(&cards[1], ArrangeCard::Physical(m) if m.path == r"\\?\OFF" && !m.active));
    match &cards[2] {
        ArrangeCard::Virtual {
            index,
            can_remove,
            topology,
            ..
        } => {
            assert_eq!(*index, 0);
            assert!(!*can_remove);
            assert_eq!(topology.as_ref().map(|m| m.path.as_str()), Some(r"\\?\V"));
        }
        ArrangeCard::Physical(_) => panic!("extended virtual must be a virtual card"),
    }
    match &cards[3] {
        ArrangeCard::Virtual {
            index,
            can_remove,
            topology,
            layout,
        } => {
            assert_eq!(*index, 1);
            assert!(*can_remove);
            assert!(topology.is_none());
            assert!(layout.capture_name.is_none());
        }
        ArrangeCard::Physical(_) => panic!("pending virtual must be a virtual card"),
    }
}

#[test]
fn arrange_cards_without_topology_keeps_layout_order() {
    let layout = vec![
        layout_panel(None, Some(r"\\.\DISPLAY1"), "Left", 0, None),
        layout_panel(None, None, "Virtual 1", 1920, Some(1)),
    ];
    let cards = arrange_cards(&layout, &[]);
    assert!(matches!(&cards[0], ArrangeCard::Physical(m) if m.label == "Left" && m.active));
    assert!(matches!(
        &cards[1],
        ArrangeCard::Virtual {
            index: 0,
            can_remove: true,
            topology: None,
            ..
        }
    ));
}
```

`index` is `virtual_number - 1`. The pending panel in the first test uses `Some(2)`, so its index is `1`. The second test's only virtual panel uses `Some(1)`, so its index is `0`.

- [ ] **Step 2: Run the test to verify it fails**

Run: `cargo test --release arrange_cards -- --test-threads=8`

Expected: FAIL compiling, `arrange_cards` / `ArrangeCard` not found.

- [ ] **Step 3: Implement `arrange_cards`**

Put this above `compose_monitors` in `src/gui/choose_monitor.rs`.

```rust
/// One Arrange on host card. Virtual rows keep their layout identity so the
/// card can call `SetMode` by index even before the OS reports the display.
enum ArrangeCard {
    Physical(TopologyMonitor),
    Virtual {
        layout: LayoutMonitor,
        topology: Option<TopologyMonitor>,
        /// `VirtualDisplayCommand::SetMode` index (`virtual_number - 1`).
        index: u8,
        /// Only the highest virtual index can be removed (`SetCount` drops the tail).
        can_remove: bool,
    },
}

fn arrange_cards(layout: &[LayoutMonitor], topology: &[TopologyMonitor]) -> Vec<ArrangeCard> {
    let mut cards = Vec::new();
    if topology.is_empty() {
        for panel in layout {
            cards.push(card_from_layout(panel, None));
        }
    } else {
        let mut used = vec![false; layout.len()];
        for monitor in topology {
            if let Some((i, panel)) = layout.iter().enumerate().find(|(i, panel)| {
                !used[*i] && panel.is_virtual && layout_matches_topology(panel, monitor)
            }) {
                used[i] = true;
                cards.push(card_from_layout(panel, Some(monitor.clone())));
            } else {
                cards.push(ArrangeCard::Physical(monitor.clone()));
            }
        }
        for (i, panel) in layout.iter().enumerate() {
            if panel.is_virtual && !used[i] {
                cards.push(card_from_layout(panel, None));
            }
        }
    }
    mark_last_virtual_removable(&mut cards);
    cards
}

fn card_from_layout(panel: &LayoutMonitor, topology: Option<TopologyMonitor>) -> ArrangeCard {
    if panel.is_virtual {
        let index = panel.virtual_number.unwrap_or(1).saturating_sub(1);
        ArrangeCard::Virtual {
            layout: panel.clone(),
            topology,
            index,
            can_remove: false,
        }
    } else if let Some(monitor) = topology {
        ArrangeCard::Physical(monitor)
    } else {
        ArrangeCard::Physical(TopologyMonitor {
            path: panel
                .path
                .clone()
                .unwrap_or_else(|| panel.label.clone()),
            capture_name: panel.capture_name.clone().unwrap_or_default(),
            label: panel.short_label(),
            connection: String::new(),
            number: panel.layout_number,
            active: true,
            primary: panel.primary,
            x: panel.x,
            y: panel.y,
            width: panel.width,
            height: panel.height,
            hz: 0,
            native_width: panel.width,
            native_height: panel.height,
            modes: Vec::new(),
        })
    }
}

fn layout_matches_topology(panel: &LayoutMonitor, monitor: &TopologyMonitor) -> bool {
    panel
        .path
        .as_deref()
        .is_some_and(|path| names_match(path, &monitor.path))
        || panel
            .capture_name
            .as_deref()
            .is_some_and(|name| names_match(name, &monitor.capture_name))
        || (monitor.active
            && panel.x == monitor.x
            && panel.y == monitor.y
            && panel.width == monitor.width
            && panel.height == monitor.height)
}

fn mark_last_virtual_removable(cards: &mut [ArrangeCard]) {
    let last = cards.iter().rev().position(|card| {
        matches!(card, ArrangeCard::Virtual { .. })
    });
    let Some(from_end) = last else {
        return;
    };
    let index = cards.len() - 1 - from_end;
    if let ArrangeCard::Virtual { can_remove, .. } = &mut cards[index] {
        *can_remove = true;
    }
}
```

`names_match` already exists in this file. `ArrangeCard` stays private to the module.

- [ ] **Step 4: Run the tests to verify they pass**

Run: `cargo test --release arrange_cards -- --test-threads=8`

Expected: both `arrange_cards_*` tests PASS.

- [ ] **Step 5: Commit**

```bash
git add src/gui/choose_monitor.rs
git commit -m "$(cat <<'EOF'
List virtual displays among Arrange on host cards.

EOF
)"
```

---

### Task 2: Mode list for a virtual card

**Files:**
- Modify: `src/gui/choose_monitor.rs` (next to `unique_resolutions` / `rates_for`)
- Test: `src/gui/choose_monitor.rs`

**Interfaces:**
- Consumes: `DisplayModeInfo`, `TopologyMonitor`, `VirtualDisplayInfo`
- Produces: `fn virtual_modes_for(current_width: u32, current_height: u32, current_hz: u32, topology: Option<&TopologyMonitor>) -> Vec<DisplayModeInfo>`

The Windows driver advertises these modes (`windows/virtual-display/driver/Driver.cpp`, `s_SampleDefaultModes`):

| Width | Height | Hz |
|---:|---:|---:|
| 1920 | 1080 | 60, 120, 144 |
| 2560 | 1440 | 60, 120, 144 |
| 3840 | 2160 | 60 |
| 1600 | 900 | 60 |
| 1024 | 768 | 60 |

When the matched topology monitor has a non-empty `modes` list, use that list (what the OS actually enumerated) instead of the table. Always include the current width/height/Hz when it is missing, so a saved custom mode still shows as the selected value. `unique_resolutions` and `rates_for` then drive the same combos as a real monitor.

- [ ] **Step 1: Write the failing test**

```rust
#[test]
fn virtual_modes_use_driver_table_until_the_os_reports_some() {
    let modes = virtual_modes_for(1920, 1080, 60, None);
    assert!(modes.iter().any(|m| m.width == 2560 && m.height == 1440 && m.hz == 144));
    assert!(modes.iter().any(|m| m.width == 1024 && m.height == 768 && m.hz == 60));
}

#[test]
fn virtual_modes_keep_a_custom_current_mode() {
    let modes = virtual_modes_for(1280, 720, 75, None);
    assert!(modes.iter().any(|m| m.width == 1280 && m.height == 720 && m.hz == 75));
}

#[test]
fn virtual_modes_prefer_topology_modes() {
    let mut monitor = topo(r"\\?\V", r"\\.\DISPLAY2", "Virtual", 1920, true);
    monitor.modes = vec![DisplayModeInfo {
        width: 1920,
        height: 1080,
        hz: 240,
        interlaced: false,
    }];
    let modes = virtual_modes_for(1920, 1080, 60, Some(&monitor));
    assert!(modes.iter().any(|m| m.hz == 240));
    assert!(modes.iter().all(|m| m.hz != 144));
    assert!(modes.iter().any(|m| m.hz == 60 && m.width == 1920));
}
```

`topo` is the helper from Task 1. `DisplayModeInfo` is already imported via `display_topology`.

- [ ] **Step 2: Run the test to verify it fails**

Run: `cargo test --release virtual_modes -- --test-threads=8`

Expected: FAIL, `virtual_modes_for` not found.

- [ ] **Step 3: Implement the mode table**

```rust
/// Modes the Windows virtual-display driver advertises before the OS lists any.
const VIRTUAL_DRIVER_MODES: &[(u32, u32, u32)] = &[
    (1920, 1080, 60),
    (1920, 1080, 120),
    (1920, 1080, 144),
    (2560, 1440, 60),
    (2560, 1440, 120),
    (2560, 1440, 144),
    (3840, 2160, 60),
    (1600, 900, 60),
    (1024, 768, 60),
];

fn virtual_modes_for(
    current_width: u32,
    current_height: u32,
    current_hz: u32,
    topology: Option<&TopologyMonitor>,
) -> Vec<DisplayModeInfo> {
    let mut modes: Vec<DisplayModeInfo> = if let Some(monitor) = topology.filter(|m| !m.modes.is_empty())
    {
        monitor.modes.clone()
    } else {
        VIRTUAL_DRIVER_MODES
            .iter()
            .map(|(width, height, hz)| DisplayModeInfo {
                width: *width,
                height: *height,
                hz: *hz,
                interlaced: false,
            })
            .collect()
    };
    if current_width > 0
        && current_height > 0
        && !modes.iter().any(|mode| {
            mode.width == current_width
                && mode.height == current_height
                && mode.hz == current_hz
                && !mode.interlaced
        })
    {
        modes.push(DisplayModeInfo {
            width: current_width,
            height: current_height,
            hz: current_hz,
            interlaced: false,
        });
    }
    modes
}
```

- [ ] **Step 4: Run the tests to verify they pass**

Run: `cargo test --release virtual_modes -- --test-threads=8`

Expected: PASS.

- [ ] **Step 5: Commit**

```bash
git add src/gui/choose_monitor.rs
git commit -m "$(cat <<'EOF'
Offer virtual-display resolutions on the same mode combos.

EOF
)"
```

---

### Task 3: Paint virtual rows in Arrange on host

**Files:**
- Modify: `src/gui/choose_monitor.rs` (`show` body around the `panel_rows` loop at line 425, `display_card` at line 691, and the **Virtual displays** block at line 574)

**Interfaces:**
- Consumes: `arrange_cards`, `virtual_modes_for`, `unique_resolutions`, `rates_for`, `display_topology_command`, `virtual_display_command`
- Produces: no new public API. `display_card` stays the physical card. New private `fn virtual_card(...)` and `fn paint_mode_combos(...) -> Option<DisplayModeInfo>`.

Behavior of a virtual card, same frame as `display_card` (panel fill, 6px corner, number in accent, semibold title):

- Title is `layout.short_label()` (`Virtual {n}`).
- Meta line is `Virtual`. When `topology` is `Some` and `connection` is non-empty, append ` · {connection}`. When `topology.primary`, append ` · Primary`. When `topology` is `None`, append ` · Waiting for the host`.
- On/off switch only when `topology` is `Some`. It sends the same `DisplayCommand::Selection` as `display_card`, including the "at least one display must stay on" lock. Turning it off does not delete the virtual display.
- Pending card (`topology` is `None`): no switch. One muted line: `Waiting for the host to report this virtual display.` Resolution and refresh stay editable.
- Resolution and refresh use `paint_mode_combos`. The current size is the topology size when the topology monitor is active and has `width > 0`, otherwise `layout.width` / `layout.height` and the saved Hz from `virtual_state.displays` matching `index` (fallback 60). Modes come from `virtual_modes_for`. A pick sends:

```rust
VirtualDisplayCommand::SetMode {
    index, // ArrangeCard::Virtual.index
    width: mode.width,
    height: mode.height,
    hz: mode.hz,
}
```

Do not also send `DisplayCommand::Mode`. The driver file is the source of truth; CCD/xrandr mode changes on these paths get overwritten the next time virtual apply extends the desktop.

- **Remove** button, outline, height 28, only when `can_remove` is true. Hover: `Remove this virtual display`. Click sends `VirtualDisplayCommand::SetCount { count: state.count.saturating_sub(1) }`. Hidden on every earlier virtual card.
- Disabled while `self.virtual_display_job.is_running()`.

Arrange on host section after the existing Refresh / Identify / Open display settings row:

1. Delete the `panel_rows` construction (lines 425–450) and the `for (i, monitor) in panel_rows` loop.
2. Build `let cards = arrange_cards(&monitors, &topology.monitors);` and the active count from physical topology monitors plus virtual cards whose topology is active or missing (`pending counts as on`). Pass that count into both card functions so the last-on lock still works.
3. `ArrangeCard::Physical` calls `display_card` unchanged.
4. `ArrangeCard::Virtual` calls `virtual_card`.
5. Under the cards, one horizontal row:
   - **Add virtual display** when `virtual_capable`, same enable rule as today (`!busy && state.count < state.max`), same `SetCount { count: state.count.saturating_add(1).min(state.max) }`.
   - **Install driver** when `virtual_capable && !state.installed`, same command as today.
   - Spinner when `busy`.
6. If `virtual_display_error` is set, amber small label. If `state.message` is non-empty, muted small label. If the host is not virtual-capable, the existing amber sentence (`This host's Computer Link build does not support virtual displays yet...`).
7. Delete the whole **Virtual displays** heading, the dummy-plug paragraph, the `n/max virtual · n physical` line, and the old Add / Remove / Install row (the block from `ui.add_space(8.0)` before `Virtual displays` through the end of that horizontal row, about lines 574–688).

`paint_mode_combos` is the resolution and refresh horizontal that `display_card` already has (the block that starts at `let resolutions = unique_resolutions` and ends at the refresh combo). Move it into:

```rust
fn paint_mode_combos(
    ui: &mut Ui,
    id_salt: impl std::hash::Hash,
    width: u32,
    height: u32,
    hz: u32,
    native_width: u32,
    native_height: u32,
    modes: &[DisplayModeInfo],
    editable: bool,
) -> Option<DisplayModeInfo>
```

Return `Some(mode)` when the user picks a different resolution or refresh. `display_card` calls `request_display_mode` with `DisplayCommand::Mode` when that returns `Some`. `virtual_card` calls `virtual_display_command` with `SetMode` instead. Copy the combo labels exactly, including `(native)` and `Refresh rate · FPS limit`.

Presets stay where they are, after the cards and the Add row, still physical-path presets. Do not put virtual indexes into presets.

- [ ] **Step 1: Extract `paint_mode_combos` and point `display_card` at it**

No behavior change for physical cards. Build and run the existing choose-monitor tests after the extract:

Run: `cargo test --release --lib choose_monitor -- --test-threads=8`

Expected: existing tests PASS.

- [ ] **Step 2: Replace `panel_rows` with `arrange_cards` and add `virtual_card`**

Follow the behavior list above. The Add / Install / error lines move to just under the card loop, still inside the Arrange on host section, before the Presets heading.

- [ ] **Step 3: Delete the Virtual displays section**

Search `src/gui/choose_monitor.rs` for `Virtual displays`. The only remaining hits should be comments, hover text, or the amber capability sentence. There is no second heading.

- [ ] **Step 4: Compile**

Run: `cargo test --release --lib arrange_cards virtual_modes -- --test-threads=8`

Expected: PASS, and the file compiles (egui changes are in the same crate).

- [ ] **Step 5: Commit**

```bash
git add src/gui/choose_monitor.rs
git commit -m "$(cat <<'EOF'
Show virtual displays as Arrange on host cards.

EOF
)"
```

---

### Task 4: Docs

**Files:**
- Modify: `docs/superpowers/specs/2026-12-09-virtual-gpu-display-design.md` (UI section)
- Modify: `README.md` (Choose Monitor paragraph, about lines 468–475)
- Modify: `docs/design.md` (`src/gui/` table row)

- [ ] **Step 1: Update the spec UI paragraph**

Replace the sentence that says Choose Monitor has a **Virtual displays** block (`virtual/max · physical`, Add / Remove) with:

> Choose Monitor lists each virtual display as a card under **Arrange on host**, in the same list as physical monitors: on/off once the OS reports it, resolution, and refresh. Add and Install driver sit under those cards. Remove is on the last virtual card only. Pending displays (not in the host probe yet) are cards labeled waiting, and they still show in the layout above. The phone Monitors tab keeps its separate add/remove controls.

Leave the limit, protocol, and platform table alone.

- [ ] **Step 2: Update README and design.md**

In the README Choose Monitor paragraph, say virtual displays are cards in **Arrange on host** (on/off, resolution, refresh, Add under the list) rather than only "show in the layout". Keep the four-monitor cap, the Windows auto-extend sentence, and the older-host note.

In `docs/design.md`, in the `src/gui/` row, replace "GPU-backed virtual displays as tangible layout monitors" with "GPU-backed virtual displays as Arrange on host cards (same on/off, resolution, and refresh as physical monitors; Add under that list)".

- [ ] **Step 3: Commit**

```bash
git add docs/superpowers/specs/2026-12-09-virtual-gpu-display-design.md README.md docs/design.md
git commit -m "$(cat <<'EOF'
Document virtual displays as Arrange on host cards.

EOF
)"
```

---

### Task 5: Verify

- [ ] **Step 1: Format and lint**

Run:

```sh
cargo fmt
cargo clippy --release --all-targets -- -D warnings
```

Expected: clean. Fix clippy findings in the new card code before continuing. `id_salt: impl Hash` may need an explicit type or `impl std::hash::Hash` plus a generic; if clippy or rustc rejects `impl Trait` in that argument position, use `fn paint_mode_combos<H: std::hash::Hash>(..., id_salt: H, ...)`.

- [ ] **Step 2: Unit tests**

Run: `cargo test --release --lib choose_monitor -- --test-threads=8`

Expected: PASS, including `arrange_cards_*`, `virtual_modes_*`, and the existing `compose_*` tests.

- [ ] **Step 3: Manual check (Windows or Linux host with the driver)**

On a host that already has Choose Monitor working:

1. Open the launcher, select that computer, **Choose Monitor**.
2. With zero virtual displays, Arrange on host shows only the real monitor cards, then **Add virtual display**. There is no **Virtual displays** heading.
3. Add one. A **Virtual 1** card appears in that list. Set 2560×1440 and 144 Hz. The card shows that mode after the status refresh. The layout panel above matches.
4. Add a second. Only **Virtual 2** shows **Remove**. Removing it leaves Virtual 1.
5. A card that says it is waiting has resolution combos and no on/off switch. Once the host reports it, the switch works and does not delete it.

If this machine cannot create a virtual display, say so and stop after the unit tests. Do not restart the installed host.

---

## Self-review

- Spec coverage: same cards, on/off, resolution, refresh, pending waiting state, Add, tail-only Remove, Install driver, four-monitor cap, no protocol change, phone and CLI untouched, docs updated. Tasks 1–4.
- Placeholder scan: none. Mode table is the driver table. Remove behavior matches `SetCount`.
- Types: `ArrangeCard::Virtual { layout, topology, index, can_remove }` is what Task 3 matches. `virtual_modes_for(width, height, hz, Option<&TopologyMonitor>)` is what Task 3 calls. `paint_mode_combos` returns `Option<DisplayModeInfo>`.
