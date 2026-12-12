//! QueryDisplayConfig / SetDisplayConfig topology read and apply.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use anyhow::{Result, bail, ensure};
use windows_sys::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
    DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_PREFERRED_MODE, DISPLAYCONFIG_DEVICE_INFO_HEADER,
    DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE,
    DISPLAYCONFIG_MODE_INFO_TYPE_TARGET, DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_SOURCE_DEVICE_NAME,
    DISPLAYCONFIG_TARGET_DEVICE_NAME, DISPLAYCONFIG_TARGET_PREFERRED_MODE,
    DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QDC_ALL_PATHS, QDC_ONLY_ACTIVE_PATHS,
    QDC_VIRTUAL_MODE_AWARE, QDC_VIRTUAL_REFRESH_RATE_AWARE, QueryDisplayConfig, SDC_ALLOW_CHANGES,
    SDC_APPLY, SDC_SAVE_TO_DATABASE, SDC_USE_DATABASE_CURRENT, SDC_USE_SUPPLIED_DISPLAY_CONFIG,
    SDC_VALIDATE, SDC_VIRTUAL_MODE_AWARE, SDC_VIRTUAL_REFRESH_RATE_AWARE, SetDisplayConfig,
};
use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, LUID};
use windows_sys::Win32::Graphics::Gdi::{
    DISPLAYCONFIG_PATH_ACTIVE, DISPLAYCONFIG_PATH_SUPPORT_VIRTUAL_MODE,
};

/// Undocumented in some SDK headers; Monitor Chooser uses `0x10`.
const DISPLAYCONFIG_PATH_BOOST_REFRESH_RATE: u32 = 0x10;

use super::layout::LayoutStore;
use super::modes;

pub const SETTLE_MS: u64 = 2000;
const INVALID_MODE: u32 = u32::MAX;
const INVALID_VIRTUAL_MODE: u32 = 0xFFFF;

#[derive(Clone, Copy)]
pub struct DisplayId {
    pub adapter: LUID,
    pub id: u32,
}

impl std::fmt::Debug for DisplayId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DisplayId")
            .field("adapter_low", &self.adapter.LowPart)
            .field("adapter_high", &self.adapter.HighPart)
            .field("id", &self.id)
            .finish()
    }
}

impl PartialEq for DisplayId {
    fn eq(&self, other: &Self) -> bool {
        self.adapter.LowPart == other.adapter.LowPart
            && self.adapter.HighPart == other.adapter.HighPart
            && self.id == other.id
    }
}
impl Eq for DisplayId {}
impl std::hash::Hash for DisplayId {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.adapter.LowPart.hash(state);
        self.adapter.HighPart.hash(state);
        self.id.hash(state);
    }
}

impl DisplayId {
    pub fn from_luid(adapter: LUID, id: u32) -> Self {
        Self { adapter, id }
    }
}

#[derive(Debug, Clone)]
pub struct Monitor {
    pub id: DisplayId,
    pub name: String,
    pub connection: String,
    pub device_path: String,
    pub desktop_name: String,
    pub active: bool,
    pub primary: bool,
    pub number: u32,
    pub width: u32,
    pub height: u32,
    pub native_width: u32,
    pub native_height: u32,
    pub x: i32,
    pub y: i32,
    pub rotation: u32,
    pub refresh: f64,
    #[allow(dead_code)]
    pub physical_refresh: f64,
    #[allow(dead_code)]
    pub dynamic_refresh: bool,
}

#[derive(Clone)]
pub struct Configuration {
    pub paths: Vec<DISPLAYCONFIG_PATH_INFO>,
    pub modes: Vec<DISPLAYCONFIG_MODE_INFO>,
}

impl std::fmt::Debug for Configuration {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Configuration")
            .field("paths", &self.paths.len())
            .field("modes", &self.modes.len())
            .finish()
    }
}

impl Configuration {
    pub fn active_targets(&self) -> HashSet<DisplayId> {
        self.paths
            .iter()
            .filter(|p| p.is_active())
            .map(|p| p.target_id())
            .collect()
    }
}

pub trait PathExt {
    fn is_active(&self) -> bool;
    fn has_virtual_mode(&self) -> bool;
    fn target_id(&self) -> DisplayId;
    fn source_id(&self) -> DisplayId;
    fn source_key(&self) -> (i32, i32, u32);
    fn set_source_mode(&mut self, index: u32);
    fn target_available(&self) -> bool;
}

impl PathExt for DISPLAYCONFIG_PATH_INFO {
    fn is_active(&self) -> bool {
        (self.flags & DISPLAYCONFIG_PATH_ACTIVE) != 0
    }

    fn has_virtual_mode(&self) -> bool {
        (self.flags & DISPLAYCONFIG_PATH_SUPPORT_VIRTUAL_MODE) != 0
    }

    fn target_id(&self) -> DisplayId {
        DisplayId::from_luid(self.targetInfo.adapterId, self.targetInfo.id)
    }

    fn source_id(&self) -> DisplayId {
        DisplayId::from_luid(self.sourceInfo.adapterId, self.sourceInfo.id)
    }

    fn source_key(&self) -> (i32, i32, u32) {
        (
            self.sourceInfo.adapterId.LowPart as i32,
            self.sourceInfo.adapterId.HighPart,
            self.sourceInfo.id,
        )
    }

    fn set_source_mode(&mut self, index: u32) {
        if self.has_virtual_mode() {
            // A path has a source mode or a clone group. Windows refuses both
            // together with ERROR_INVALID_PARAMETER.
            self.sourceInfo.Anonymous.modeInfoIdx = (index << 16) | INVALID_VIRTUAL_MODE;
        } else {
            self.sourceInfo.Anonymous.modeInfoIdx = index;
        }
    }

    fn target_available(&self) -> bool {
        self.targetInfo.targetAvailable != 0
    }
}

pub fn source_mode_index(path: &DISPLAYCONFIG_PATH_INFO) -> u32 {
    let idx = unsafe { path.sourceInfo.Anonymous.modeInfoIdx };
    if path.has_virtual_mode() {
        idx >> 16
    } else {
        idx
    }
}

fn target_mode_index(path: &DISPLAYCONFIG_PATH_INFO) -> u32 {
    let idx = unsafe { path.targetInfo.Anonymous.modeInfoIdx };
    if path.has_virtual_mode() {
        idx >> 16
    } else {
        idx
    }
}

fn supports_virtual_refresh() -> bool {
    // Windows 11+; safe to request on older builds (flags ignored when unsupported).
    true
}

pub fn read(active_only: bool) -> Result<Configuration> {
    let mut flags = if active_only {
        QDC_ONLY_ACTIVE_PATHS
    } else {
        QDC_ALL_PATHS
    } | QDC_VIRTUAL_MODE_AWARE;
    if supports_virtual_refresh() {
        flags |= QDC_VIRTUAL_REFRESH_RATE_AWARE;
    }
    for _ in 0..5 {
        let mut path_count = 0u32;
        let mut mode_count = 0u32;
        // SAFETY: standard CCD buffer-size query.
        let size_err =
            unsafe { GetDisplayConfigBufferSizes(flags, &mut path_count, &mut mode_count) };
        check(size_err, "Read displays")?;
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
        // SAFETY: buffers sized from GetDisplayConfigBufferSizes.
        let result = unsafe {
            QueryDisplayConfig(
                flags,
                &mut path_count,
                paths.as_mut_ptr(),
                &mut mode_count,
                modes.as_mut_ptr(),
                std::ptr::null_mut(),
            )
        };
        if result == ERROR_INSUFFICIENT_BUFFER {
            continue;
        }
        check(result, "Read displays")?;
        paths.truncate(path_count as usize);
        modes.truncate(mode_count as usize);
        return Ok(Configuration { paths, modes });
    }
    bail!("Windows is still updating the display layout. Try again.")
}

pub fn wait_for_targets(expected: &HashSet<DisplayId>, timeout: Duration) -> Result<Configuration> {
    let deadline = Instant::now() + timeout;
    loop {
        let current = read(true)?;
        if &current.active_targets() == expected || Instant::now() >= deadline {
            return Ok(current);
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

pub fn read_settled(timeout: Duration) -> Result<(Configuration, Configuration)> {
    let deadline = Instant::now() + timeout;
    loop {
        let all = read(false)?;
        let active = read(true)?;
        if active.active_targets() == all.active_targets() {
            return Ok((all, active));
        }
        if Instant::now() >= deadline {
            bail!("Windows is updating the layout. Refresh and try again.");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

pub fn list(configuration: &Configuration, include_details: bool) -> Vec<Monitor> {
    let mut groups: HashMap<DisplayId, Vec<DISPLAYCONFIG_PATH_INFO>> = HashMap::new();
    for path in &configuration.paths {
        if path.is_active() || path.target_available() {
            groups.entry(path.target_id()).or_default().push(*path);
        }
    }
    let mut ids: Vec<_> = groups.keys().copied().collect();
    ids.sort_by_key(|id| (id.adapter.HighPart, id.adapter.LowPart, id.id));

    let mut monitors = Vec::new();
    for id in ids {
        let paths = &groups[&id];
        let path = paths.iter().max_by_key(|p| p.is_active()).copied().unwrap();
        let (name, device_path, connection) = target_name(&path);
        let source_index = source_mode_index(&path);
        let source_mode = configuration.modes.get(source_index as usize).copied();
        let has_source = path.is_active()
            && source_mode.is_some_and(|m| m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE);
        // Windows CCD treats the source at (0,0) as primary after a saved layout
        // (same rule as Monitor Chooser). GDI "primary" is not exposed on paths.
        let (width, height, x, y, primary) = if has_source {
            let mode = unsafe { source_mode.unwrap().Anonymous.sourceMode };
            (
                mode.width,
                mode.height,
                mode.position.x,
                mode.position.y,
                mode.position.x == 0 && mode.position.y == 0,
            )
        } else {
            (0, 0, 0, 0, false)
        };
        let (mut native_w, mut native_h) = (0u32, 0u32);
        if include_details {
            if let Some((w, h)) = preferred_size(&path) {
                if path.targetInfo.rotation == 2 || path.targetInfo.rotation == 4 {
                    native_w = h;
                    native_h = w;
                } else {
                    native_w = w;
                    native_h = h;
                }
            }
        }
        let mut width = width;
        let mut height = height;
        if width == 0 && height == 0 && native_w > 0 {
            width = native_w;
            height = native_h;
        }
        let desktop_name = if include_details && path.is_active() {
            source_name(&path)
        } else {
            String::new()
        };
        let (refresh, physical) = if include_details && path.is_active() {
            let refresh = rate(
                path.targetInfo.refreshRate.Numerator,
                path.targetInfo.refreshRate.Denominator,
            );
            let target_index = target_mode_index(&path);
            let physical = configuration
                .modes
                .get(target_index as usize)
                .filter(|m| m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_TARGET)
                .map(|m| {
                    let signal = unsafe { m.Anonymous.targetMode.targetVideoSignalInfo };
                    rate(signal.vSyncFreq.Numerator, signal.vSyncFreq.Denominator)
                })
                .unwrap_or(0.0);
            (if refresh > 0.0 { refresh } else { physical }, physical)
        } else {
            (0.0, 0.0)
        };
        monitors.push(Monitor {
            id,
            name: if name.trim().is_empty() {
                "Monitor".into()
            } else {
                name.trim().to_owned()
            },
            connection,
            device_path,
            desktop_name,
            active: path.is_active(),
            primary,
            number: (monitors.len() as u32) + 1,
            width,
            height,
            native_width: native_w,
            native_height: native_h,
            x,
            y,
            rotation: path.targetInfo.rotation as u32,
            refresh,
            physical_refresh: physical,
            dynamic_refresh: (path.flags & DISPLAYCONFIG_PATH_BOOST_REFRESH_RATE) != 0,
        });
    }
    monitors
}

pub fn build(current: &Configuration, selected: &HashSet<DisplayId>) -> Result<Configuration> {
    ensure!(!selected.is_empty(), "Select at least one monitor.");
    let mut candidates: HashMap<DisplayId, Vec<DISPLAYCONFIG_PATH_INFO>> = HashMap::new();
    for path in &current.paths {
        if selected.contains(&path.target_id()) && (path.is_active() || path.target_available()) {
            candidates.entry(path.target_id()).or_default().push(*path);
        }
    }
    ensure!(
        candidates.len() == selected.len(),
        "A selected monitor is no longer connected. Refresh the list."
    );

    let mut active: Vec<DISPLAYCONFIG_PATH_INFO> = current
        .paths
        .iter()
        .copied()
        .filter(|p| p.is_active() && selected.contains(&p.target_id()))
        .collect();
    let mut reserved: HashSet<DisplayId> = active.iter().map(|p| p.source_id()).collect();
    let mut assignments: HashMap<DisplayId, DISPLAYCONFIG_PATH_INFO> = HashMap::new();
    let mut added: Vec<DisplayId> = selected
        .iter()
        .copied()
        .filter(|id| !active.iter().any(|p| p.target_id() == *id))
        .collect();

    let assign_ok = added.iter().all(|id| {
        assign_source(
            *id,
            &candidates,
            &mut reserved,
            &mut assignments,
            &mut HashSet::new(),
        )
    });
    if !assign_ok {
        assignments.clear();
        reserved.clear();
        ensure!(
            candidates.keys().all(|id| {
                assign_source(
                    *id,
                    &candidates,
                    &mut reserved,
                    &mut assignments,
                    &mut HashSet::new(),
                )
            }),
            "Windows has no independent display paths for this combination."
        );
        active.clear();
        added = candidates.keys().copied().collect();
    }

    let assigned_by_target: HashMap<_, _> =
        assignments.values().map(|p| (p.target_id(), *p)).collect();
    let mut paths: Vec<_> = active;
    for id in &added {
        let mut path = assigned_by_target[id];
        if !path.is_active() {
            path = without_modes(path);
        }
        paths.push(path);
    }

    let mut indices = HashMap::new();
    let mut modes = Vec::new();
    for path in &mut paths {
        if path.has_virtual_mode() {
            let source_raw = unsafe { path.sourceInfo.Anonymous.modeInfoIdx };
            let target_raw = unsafe { path.targetInfo.Anonymous.modeInfoIdx };
            let source = copy_mode(
                source_raw >> 16,
                INVALID_VIRTUAL_MODE,
                current,
                &mut indices,
                &mut modes,
            );
            let desktop = copy_mode(
                target_raw & 0xFFFF,
                INVALID_VIRTUAL_MODE,
                current,
                &mut indices,
                &mut modes,
            );
            let target = copy_mode(
                target_raw >> 16,
                INVALID_VIRTUAL_MODE,
                current,
                &mut indices,
                &mut modes,
            );
            path.sourceInfo.Anonymous.modeInfoIdx = (source << 16) | (source_raw & 0xFFFF);
            path.targetInfo.Anonymous.modeInfoIdx = (target << 16) | desktop;
            let _ = desktop;
        } else {
            let source_raw = unsafe { path.sourceInfo.Anonymous.modeInfoIdx };
            let target_raw = unsafe { path.targetInfo.Anonymous.modeInfoIdx };
            path.sourceInfo.Anonymous.modeInfoIdx =
                copy_mode(source_raw, INVALID_MODE, current, &mut indices, &mut modes);
            path.targetInfo.Anonymous.modeInfoIdx =
                copy_mode(target_raw, INVALID_MODE, current, &mut indices, &mut modes);
        }
    }

    if !modes.iter().any(|m| {
        m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE
            && unsafe {
                m.Anonymous.sourceMode.position.x == 0 && m.Anonymous.sourceMode.position.y == 0
            }
    }) {
        if let Some(primary) = modes
            .iter()
            .find(|m| m.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE)
        {
            let ox = unsafe { primary.Anonymous.sourceMode.position.x };
            let oy = unsafe { primary.Anonymous.sourceMode.position.y };
            for mode in &mut modes {
                if mode.infoType == DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE {
                    unsafe {
                        mode.Anonymous.sourceMode.position.x -= ox;
                        mode.Anonymous.sourceMode.position.y -= oy;
                    }
                }
            }
        }
    }

    assign_clone_groups(&mut paths);
    Ok(Configuration { paths, modes })
}

fn assign_source(
    target: DisplayId,
    candidates: &HashMap<DisplayId, Vec<DISPLAYCONFIG_PATH_INFO>>,
    reserved: &mut HashSet<DisplayId>,
    assignments: &mut HashMap<DisplayId, DISPLAYCONFIG_PATH_INFO>,
    visited: &mut HashSet<DisplayId>,
) -> bool {
    let Some(paths) = candidates.get(&target) else {
        return false;
    };
    let mut ordered = paths.clone();
    ordered.sort_by_key(|p| assignments.contains_key(&p.source_id()));
    for path in ordered {
        let source = path.source_id();
        if reserved.contains(&source) || !visited.insert(source) {
            continue;
        }
        let can = match assignments.get(&source).copied() {
            None => true,
            Some(existing) => assign_source(
                existing.target_id(),
                candidates,
                reserved,
                assignments,
                visited,
            ),
        };
        if can {
            assignments.insert(source, path);
            return true;
        }
    }
    false
}

fn without_modes(mut path: DISPLAYCONFIG_PATH_INFO) -> DISPLAYCONFIG_PATH_INFO {
    path.flags |= DISPLAYCONFIG_PATH_ACTIVE;
    path.flags &= !DISPLAYCONFIG_PATH_BOOST_REFRESH_RATE;
    if path.has_virtual_mode() {
        path.sourceInfo.Anonymous.modeInfoIdx = (INVALID_VIRTUAL_MODE << 16) | INVALID_VIRTUAL_MODE;
    } else {
        path.sourceInfo.Anonymous.modeInfoIdx = INVALID_MODE;
    }
    path.targetInfo.Anonymous.modeInfoIdx = INVALID_MODE;
    path.targetInfo.refreshRate.Numerator = 0;
    path.targetInfo.refreshRate.Denominator = 0;
    path.targetInfo.scanLineOrdering = 0;
    path
}

fn assign_clone_groups(paths: &mut [DISPLAYCONFIG_PATH_INFO]) {
    let mut groups: HashMap<(i32, i32, u32), u32> = HashMap::new();
    let mut used = HashSet::new();
    for path in paths.iter().filter(|p| p.has_virtual_mode()) {
        let mode = unsafe { path.sourceInfo.Anonymous.modeInfoIdx };
        let group = mode & 0xFFFF;
        if source_mode_index(path) == INVALID_VIRTUAL_MODE && group != INVALID_VIRTUAL_MODE {
            used.insert(group);
            groups.insert(path.source_key(), group);
        }
    }
    let mut next = 0u32;
    for path in paths.iter_mut() {
        if !path.has_virtual_mode() {
            continue;
        }
        let mode = unsafe { path.sourceInfo.Anonymous.modeInfoIdx };
        if mode != INVALID_MODE {
            continue;
        }
        let group = *groups.entry(path.source_key()).or_insert_with(|| {
            while used.contains(&next) {
                next += 1;
            }
            let g = next;
            used.insert(g);
            next += 1;
            g
        });
        path.sourceInfo.Anonymous.modeInfoIdx = (INVALID_VIRTUAL_MODE << 16) | group;
    }
}

fn copy_mode(
    index: u32,
    invalid: u32,
    current: &Configuration,
    indices: &mut HashMap<u32, u32>,
    modes: &mut Vec<DISPLAYCONFIG_MODE_INFO>,
) -> u32 {
    if index == invalid {
        return invalid;
    }
    *indices.entry(index).or_insert_with(|| {
        let mapped = modes.len() as u32;
        modes.push(current.modes[index as usize]);
        mapped
    })
}

fn choose_modes(plan: Configuration) -> Configuration {
    let mut paths = plan.paths;
    for path in &mut paths {
        path.targetInfo.Anonymous.modeInfoIdx = INVALID_MODE;
        path.targetInfo.refreshRate.Numerator = 0;
        path.targetInfo.refreshRate.Denominator = 0;
        path.targetInfo.scanLineOrdering = 0;
        path.flags &= !DISPLAYCONFIG_PATH_BOOST_REFRESH_RATE;
    }
    Configuration {
        paths,
        modes: plan.modes,
    }
}

fn set(configuration: &Configuration, flags: u32) -> i32 {
    let mut flags = flags | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_VIRTUAL_MODE_AWARE;
    if supports_virtual_refresh() {
        flags |= SDC_VIRTUAL_REFRESH_RATE_AWARE;
    }
    let modes_ptr = if configuration.modes.is_empty() {
        std::ptr::null()
    } else {
        configuration.modes.as_ptr()
    };
    // SAFETY: path/mode arrays match SetDisplayConfig contract.
    unsafe {
        SetDisplayConfig(
            configuration.paths.len() as u32,
            configuration.paths.as_ptr(),
            configuration.modes.len() as u32,
            modes_ptr,
            flags,
        )
    }
}

pub fn preview(current: &Configuration, selected: &HashSet<DisplayId>) -> Result<()> {
    let mut remembered = LayoutStore::load();
    let connected = list(current, true);
    remembered.capture(&connected);
    let built = build(current, selected)?;
    // Where displays go must never decide whether they can be turned on.
    let (plan, options) = match validate(remembered.apply(&built, &connected)) {
        Ok(accepted) => accepted,
        Err(e) => {
            log::warn!("turning on displays without their remembered positions: {e:#}");
            validate(built)?
        }
    };
    check(
        set(&plan, SDC_APPLY | options) as u32,
        "Apply selected displays",
    )?;

    let added: HashSet<_> = selected
        .difference(&current.active_targets())
        .copied()
        .collect();
    let applied = wait_for_targets(selected, Duration::from_millis(SETTLE_MS * 2))?;
    ensure!(
        applied.active_targets() == *selected,
        "Windows activated a different set of monitors."
    );
    if added.is_empty() {
        return Ok(());
    }
    let enabled = list(&applied, true);
    for monitor in enabled.iter().filter(|m| added.contains(&m.id)) {
        let clones = enabled
            .iter()
            .filter(|o| o.desktop_name == monitor.desktop_name)
            .count();
        if clones == 1 {
            let _ = modes::use_native_supported(
                &monitor.desktop_name,
                monitor.native_width,
                monitor.native_height,
            );
        }
    }
    if let Err(e) = put_in_place(&remembered) {
        log::warn!("the displays are on, but not where they were: {e:#}");
    }
    Ok(())
}

/// The plan as Windows will accept it, and the flags to apply it with.
fn validate(mut plan: Configuration) -> Result<(Configuration, u32)> {
    let mut options = 0u32;
    let mut result = set(&plan, SDC_VALIDATE);
    if result == 1610 {
        options = SDC_ALLOW_CHANGES;
        result = set(&plan, SDC_VALIDATE | options);
    }
    if result == 1610 && !plan.modes.is_empty() {
        plan = choose_modes(plan);
        result = set(&plan, SDC_VALIDATE | options);
    }
    check(result as u32, "Validate selected displays")?;
    Ok((plan, options))
}

/// Moves the displays that are on to their remembered positions.
fn put_in_place(remembered: &LayoutStore) -> Result<()> {
    let applied = read(true)?;
    let arranged = remembered.apply(&applied, &list(&applied, true));
    let moved = arranged.paths.iter().any(|path| {
        let Some(original) = applied
            .paths
            .iter()
            .find(|c| c.target_id() == path.target_id())
        else {
            return false;
        };
        let first = unsafe {
            arranged.modes[source_mode_index(path) as usize]
                .Anonymous
                .sourceMode
        };
        let second = unsafe {
            applied.modes[source_mode_index(original) as usize]
                .Anonymous
                .sourceMode
        };
        first.position.x != second.position.x || first.position.y != second.position.y
    });
    if moved {
        check(
            set(&arranged, SDC_VALIDATE) as u32,
            "Validate remembered monitor positions",
        )?;
        check(
            set(&arranged, SDC_APPLY) as u32,
            "Restore remembered monitor positions",
        )?;
    }
    Ok(())
}

/// Move active sources to the given desktop origins without changing modes.
pub fn apply_positions(positions: &[(String, i32, i32)]) -> Result<()> {
    ensure!(
        !positions.is_empty(),
        "Choose at least one display position to apply."
    );
    let current = read(true)?;
    let connected = list(&current, true);
    let active: Vec<_> = connected.iter().filter(|m| m.active).cloned().collect();
    ensure!(!active.is_empty(), "No active displays to arrange.");

    let wanted: HashMap<String, (i32, i32)> = positions
        .iter()
        .map(|(path, x, y)| (path.to_ascii_lowercase(), (*x, *y)))
        .collect();
    for monitor in &active {
        ensure!(
            wanted.contains_key(&monitor.device_path.to_ascii_lowercase()),
            "Missing a position for {}.",
            if monitor.name.is_empty() {
                monitor.device_path.as_str()
            } else {
                monitor.name.as_str()
            }
        );
    }

    let before_modes: HashMap<_, _> = active
        .iter()
        .filter_map(|m| {
            let path = current
                .paths
                .iter()
                .find(|p| p.is_active() && p.target_id() == m.id)?;
            let mode = unsafe {
                current.modes[source_mode_index(path) as usize]
                    .Anonymous
                    .sourceMode
            };
            Some((
                m.device_path.to_ascii_lowercase(),
                (mode.width, mode.height),
            ))
        })
        .collect();

    let mut remembered = LayoutStore::load();
    remembered.set_positions(&connected, positions);
    let arranged = remembered.apply(&current, &connected);

    for monitor in &active {
        let path = arranged
            .paths
            .iter()
            .find(|p| p.is_active() && p.target_id() == monitor.id)
            .ok_or_else(|| anyhow::anyhow!("Display path missing after arrange."))?;
        let mode = unsafe {
            arranged.modes[source_mode_index(path) as usize]
                .Anonymous
                .sourceMode
        };
        let Some((width, height)) = before_modes.get(&monitor.device_path.to_ascii_lowercase())
        else {
            continue;
        };
        ensure!(
            mode.width == *width && mode.height == *height,
            "Arranging displays must not change resolution or refresh."
        );
    }

    check(
        set(&arranged, SDC_VALIDATE) as u32,
        "Validate monitor positions",
    )?;
    check(set(&arranged, SDC_APPLY) as u32, "Apply monitor positions")?;

    let after = read(true)?;
    ensure!(
        after.active_targets() == current.active_targets(),
        "The connected displays changed while arranging."
    );
    Ok(())
}

/// Saves where the displays that are on are, for when one is turned off and
/// on again. Only once a person kept them there: a move that is undone must
/// leave nothing behind.
pub fn remember_positions(kept: &Configuration) {
    let connected = list(kept, true);
    let positions: Vec<_> = connected
        .iter()
        .filter(|monitor| monitor.active)
        .map(|monitor| (monitor.device_path.clone(), monitor.x, monitor.y))
        .collect();
    let mut remembered = LayoutStore::load();
    remembered.set_positions(&connected, &positions);
    remembered.save();
}

pub fn save(current: &Configuration) -> Result<()> {
    check(
        set(current, SDC_APPLY | SDC_SAVE_TO_DATABASE) as u32,
        "Keep this display layout",
    )
}

pub fn restore(previous: &Configuration) -> Result<bool> {
    if set(previous, SDC_APPLY) == 0 {
        return Ok(true);
    }
    // SAFETY: empty arrays with SDC_USE_DATABASE_CURRENT restore last saved layout.
    let result = unsafe {
        SetDisplayConfig(
            0,
            std::ptr::null(),
            0,
            std::ptr::null(),
            SDC_APPLY | SDC_USE_DATABASE_CURRENT,
        )
    };
    check(result as u32, "Restore the last saved display layout")?;
    Ok(false)
}

fn target_name(path: &DISPLAYCONFIG_PATH_INFO) -> (String, String, String) {
    let mut request = DISPLAYCONFIG_TARGET_DEVICE_NAME {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
            size: std::mem::size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32,
            adapterId: path.targetInfo.adapterId,
            id: path.targetInfo.id,
        },
        ..unsafe { std::mem::zeroed() }
    };
    // SAFETY: filled header points at a TargetName packet.
    let _ = unsafe { DisplayConfigGetDeviceInfo(&mut request.header) };
    let name = utf16_nul(&request.monitorFriendlyDeviceName);
    let device_path = utf16_nul(&request.monitorDevicePath);
    let connection = connection_name(path.targetInfo.outputTechnology);
    (name, device_path, connection)
}

fn source_name(path: &DISPLAYCONFIG_PATH_INFO) -> String {
    let mut request = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
            size: std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
            adapterId: path.sourceInfo.adapterId,
            id: path.sourceInfo.id,
        },
        ..unsafe { std::mem::zeroed() }
    };
    let _ = unsafe { DisplayConfigGetDeviceInfo(&mut request.header) };
    utf16_nul(&request.viewGdiDeviceName)
}

fn preferred_size(path: &DISPLAYCONFIG_PATH_INFO) -> Option<(u32, u32)> {
    let mut request = DISPLAYCONFIG_TARGET_PREFERRED_MODE {
        header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_PREFERRED_MODE,
            size: std::mem::size_of::<DISPLAYCONFIG_TARGET_PREFERRED_MODE>() as u32,
            adapterId: path.targetInfo.adapterId,
            id: path.targetInfo.id,
        },
        ..unsafe { std::mem::zeroed() }
    };
    let result = unsafe { DisplayConfigGetDeviceInfo(&mut request.header) };
    (result == 0).then_some((request.width, request.height))
}

fn utf16_nul(buf: &[u16]) -> String {
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..len])
}

fn rate(numerator: u32, denominator: u32) -> f64 {
    if denominator == 0 {
        0.0
    } else {
        f64::from(numerator) / f64::from(denominator)
    }
}

fn connection_name(connector: i32) -> String {
    match connector {
        0 => "VGA",
        4 => "DVI",
        5 => "HDMI",
        6 | 11 | 13 | -2147483648 => "Built-in display",
        10 => "DisplayPort",
        15 => "Wireless",
        16 | 17 => "Indirect display",
        18 => "DisplayPort USB tunnel",
        _ => "Display",
    }
    .into()
}

pub(crate) struct CaptureRow {
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
}

/// Active paths that have a GDI source name, `DISPLAY2` before `DISPLAY10`.
pub(crate) fn to_capture_screens(monitors: &[Monitor]) -> Vec<CaptureRow> {
    let mut rows: Vec<&Monitor> = monitors
        .iter()
        .filter(|monitor| {
            monitor.active
                && !monitor.desktop_name.is_empty()
                && monitor.width > 0
                && monitor.height > 0
        })
        .collect();
    rows.sort_by(|a, b| {
        gdi_ordinal(&a.desktop_name)
            .cmp(&gdi_ordinal(&b.desktop_name))
            .then_with(|| a.desktop_name.cmp(&b.desktop_name))
    });
    rows.into_iter()
        .map(|monitor| CaptureRow {
            name: monitor.desktop_name.clone(),
            x: monitor.x,
            y: monitor.y,
            width: monitor.width,
            height: monitor.height,
            primary: monitor.primary,
        })
        .collect()
}

fn gdi_ordinal(name: &str) -> u32 {
    let digits: String = name
        .chars()
        .rev()
        .take_while(|c| c.is_ascii_digit())
        .collect::<String>()
        .chars()
        .rev()
        .collect();
    digits.parse().unwrap_or(u32::MAX)
}

fn check(result: u32, operation: &str) -> Result<()> {
    if result == 0 {
        return Ok(());
    }
    let detail = if result == 5 {
        "Run Computer Link from the local Windows desktop.".into()
    } else {
        format!("Win32 error {result}")
    };
    bail!("{operation} failed ({result}). {detail}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Foundation::LUID;

    fn monitor(name: &str, active: bool, width: u32, height: u32) -> Monitor {
        Monitor {
            id: DisplayId::from_luid(
                LUID {
                    LowPart: 0,
                    HighPart: 0,
                },
                0,
            ),
            name: name.into(),
            connection: String::new(),
            device_path: String::new(),
            desktop_name: name.into(),
            active,
            primary: false,
            number: 1,
            width,
            height,
            native_width: width,
            native_height: height,
            x: 0,
            y: 0,
            rotation: 1,
            refresh: 60.0,
            physical_refresh: 60.0,
            dynamic_refresh: false,
        }
    }

    #[test]
    fn capture_screens_sort_gdi_names_and_skip_blank_ones() {
        let mut ten = monitor(r"\\.\DISPLAY10", true, 1920, 1080);
        ten.x = 1920;
        let mut two = monitor(r"\\.\DISPLAY2", true, 2560, 1440);
        two.primary = true;
        let mut blank = monitor("", true, 800, 600);
        blank.desktop_name.clear();
        let inactive = monitor(r"\\.\DISPLAY3", false, 1920, 1080);
        let rows = to_capture_screens(&[ten, blank, inactive, two]);
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].name, r"\\.\DISPLAY2");
        assert!(rows[0].primary);
        assert_eq!(rows[1].name, r"\\.\DISPLAY10");
        assert_eq!(rows[1].x, 1920);
    }

    /// What Windows checks first, and answers with ERROR_INVALID_PARAMETER.
    fn assert_well_formed(plan: &Configuration) {
        for path in &plan.paths {
            let index = source_mode_index(path);
            if path.has_virtual_mode() {
                let group = unsafe { path.sourceInfo.Anonymous.modeInfoIdx } & 0xFFFF;
                assert!(
                    (index == INVALID_VIRTUAL_MODE) != (group == INVALID_VIRTUAL_MODE),
                    "a source mode or a clone group, not {index:#x} and {group:#x}"
                );
            }
            if let Some(mode) = plan.modes.get(index as usize) {
                assert_eq!(mode.infoType, DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE);
                assert_eq!(mode.id, path.sourceInfo.id, "another source's mode");
            }
        }
    }

    #[test]
    fn a_display_turned_on_at_its_remembered_place_is_well_formed() {
        for virtual_mode in [0, DISPLAYCONFIG_PATH_SUPPORT_VIRTUAL_MODE] {
            let mut on = DISPLAYCONFIG_PATH_INFO {
                flags: DISPLAYCONFIG_PATH_ACTIVE | virtual_mode,
                ..Default::default()
            };
            on.sourceInfo.id = 1;
            on.targetInfo.id = 10;
            on.targetInfo.Anonymous.modeInfoIdx = INVALID_MODE;
            on.set_source_mode(0);
            let mut off = without_modes(on);
            off.flags = virtual_mode;
            off.sourceInfo.id = 0;
            off.targetInfo.id = 20;
            off.targetInfo.targetAvailable = 1;
            let mut mode = DISPLAYCONFIG_MODE_INFO {
                infoType: DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE,
                id: 1,
                ..Default::default()
            };
            mode.Anonymous.sourceMode.width = 1920;
            mode.Anonymous.sourceMode.height = 1080;
            let current = Configuration {
                paths: vec![on, off],
                modes: vec![mode],
            };
            let connected = [("on", on), ("off", off)].map(|(name, path)| Monitor {
                id: path.target_id(),
                device_path: name.into(),
                ..monitor(name, path.is_active(), 1920, 1080)
            });
            let remembered = LayoutStore::remembering(&[("on", 0), ("off", 1920)]);
            let select = |monitors: &[Monitor]| {
                let targets = monitors.iter().map(|monitor| monitor.id).collect();
                let plan = remembered.apply(&build(&current, &targets).unwrap(), &connected);
                assert_eq!(plan.active_targets(), targets);
                assert_well_formed(&plan);
                plan.paths
                    .iter()
                    .map(|path| {
                        let mode = plan.modes[source_mode_index(path) as usize];
                        unsafe { mode.Anonymous.sourceMode.position.x }
                    })
                    .collect::<Vec<_>>()
            };
            assert_eq!(select(&connected), [0, 1920], "both");
            assert_eq!(select(&connected[1..]), [0], "only the one that was off");
            assert_eq!(select(&connected[..1]), [0], "nothing turned on");
        }
    }

    /// Asks Windows, and changes nothing. README "Tests" says when to run it.
    #[test]
    #[ignore = "needs a Windows desktop with more than one display"]
    fn windows_accepts_every_set_of_displays() {
        let current = read(false).unwrap();
        let connected = list(&current, true);
        let remembered = LayoutStore::load();
        let mut refused = Vec::new();
        for set_of in 1u32..1 << connected.len() {
            let chosen: Vec<_> = (0..connected.len())
                .filter(|i| set_of & (1 << i) != 0)
                .map(|i| &connected[i])
                .collect();
            let targets = chosen.iter().map(|monitor| monitor.id).collect();
            let plan = build(&current, &targets).map(|plan| remembered.apply(&plan, &connected));
            let accepted = plan.and_then(|plan| {
                assert_well_formed(&plan);
                validate(plan)
            });
            let names: Vec<_> = chosen.iter().map(|monitor| &monitor.name).collect();
            println!("{names:?}: {}", accepted.is_ok());
            if let Err(e) = accepted {
                refused.push(format!("{names:?}: {e:#}"));
            }
        }
        assert!(refused.is_empty(), "{}", refused.join("\n"));
    }
}
