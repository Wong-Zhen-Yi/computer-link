//! Force Windows to extend newly created Computer Link IddCx monitors.
//!
//! After VDD creates a target, Windows often leaves it inactive or cloned.
//! Choose Monitor then shows a "pending" panel until something activates it.
//! This module is that something: QueryDisplayConfig → plan → SetDisplayConfig.
//!
//! Already-active physical paths keep their CCD mode entries (resolution and
//! refresh rate) so Add/Remove does not reset the user's FPS settings.

use std::collections::HashMap;
use std::time::Duration;

use anyhow::{Result, bail};

use windows_sys::Win32::Devices::Display::{
    DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO, GetDisplayConfigBufferSizes, QDC_ALL_PATHS,
    QueryDisplayConfig, SDC_ALLOW_CHANGES, SDC_APPLY, SDC_SAVE_TO_DATABASE,
    SDC_USE_SUPPLIED_DISPLAY_CONFIG, SetDisplayConfig,
};
use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, LUID};
use windows_sys::Win32::Graphics::Gdi::{
    DISPLAYCONFIG_PATH_ACTIVE, DISPLAYCONFIG_PATH_MODE_IDX_INVALID,
};

use super::extend_plan::{self, DesiredPath, PathFact};

const POLL_ATTEMPTS: usize = 40;
const POLL_GAP: Duration = Duration::from_millis(250);
const INVALID_MODE: u32 = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;

/// Ensure every available monitor path is active on its own extended source.
///
/// Soft-fails by returning `Err` — callers must not undo the VDD count change.
pub(super) fn ensure_virtual_displays_extended(expected_virtual: u8) -> Result<usize> {
    // Do not call SDC_TOPOLOGY_EXTEND here: that topology-only apply lets
    // Windows re-pick modes for every monitor and can change refresh rates.
    //
    // A physical-only layout is already "extended", so giving up on the first
    // empty plan reports success before the new IddCx monitor has arrived.

    let mut activated_total = 0usize;
    for _attempt in 0..POLL_ATTEMPTS {
        let (mut paths, modes) = query_paths()?;
        let facts = path_facts(&paths);
        if extend_plan::extension_settled(&facts, expected_virtual) {
            return Ok(activated_total);
        }
        let Some(desired) = extend_plan::plan_extended_desktop(&facts) else {
            std::thread::sleep(POLL_GAP);
            continue;
        };

        let before = paths.iter().filter(|p| path_is_active(p)).count();
        let out_modes = apply_desired_preserving_modes(&mut paths, &modes, &desired);
        set_paths(&paths, &out_modes)?;
        let after_paths = query_paths().map(|(p, _)| p).unwrap_or_default();
        let after = after_paths.iter().filter(|p| path_is_active(p)).count();
        if after > before {
            activated_total += after - before;
        }

        let facts_after = path_facts(&after_paths);
        if extend_plan::extension_settled(&facts_after, expected_virtual) {
            return Ok(activated_total);
        }
        std::thread::sleep(POLL_GAP);
    }

    let (paths, _) = query_paths()?;
    if extend_plan::extension_settled(&path_facts(&paths), expected_virtual) {
        return Ok(activated_total);
    }
    bail!(
        "Windows did not extend the new virtual display in time. Open Settings → System → Display and set Multiple displays to Extend."
    )
}

/// `(active, inactive-but-available)` IddCx targets currently in CCD.
pub(super) fn indirect_counts() -> Option<(usize, usize)> {
    let (paths, _) = query_paths().ok()?;
    let facts = path_facts(&paths);
    let active = facts
        .iter()
        .filter(|f| f.indirect && f.active && f.target_available)
        .count();
    let inactive = facts
        .iter()
        .filter(|f| f.indirect && f.target_available && !f.active)
        .count();
    Some((active, inactive))
}

fn path_is_active(path: &DISPLAYCONFIG_PATH_INFO) -> bool {
    path.flags & DISPLAYCONFIG_PATH_ACTIVE != 0
}

fn path_facts(paths: &[DISPLAYCONFIG_PATH_INFO]) -> Vec<PathFact> {
    paths
        .iter()
        .enumerate()
        .map(|(path_index, path)| PathFact {
            path_index,
            adapter_low: path.targetInfo.adapterId.LowPart,
            adapter_high: path.targetInfo.adapterId.HighPart,
            source_id: path.sourceInfo.id,
            target_id: path.targetInfo.id,
            active: path_is_active(path),
            target_available: path.targetInfo.targetAvailable != 0,
            indirect: extend_plan::is_indirect_tech(path.targetInfo.outputTechnology),
        })
        .collect()
}

/// Activate `desired` paths. Paths that stay active on the same source keep
/// their CCD mode indices (and thus resolution / refresh). New or reassigned
/// paths get invalid mode indices so Windows can pick a mode for those only.
fn apply_desired_preserving_modes(
    paths: &mut [DISPLAYCONFIG_PATH_INFO],
    modes: &[DISPLAYCONFIG_MODE_INFO],
    desired: &[DesiredPath],
) -> Vec<DISPLAYCONFIG_MODE_INFO> {
    // Snapshot before we clear ACTIVE / rewrite ids.
    let snapshot: Vec<(bool, u32, u32, u32)> = paths
        .iter()
        .map(|p| {
            (
                path_is_active(p),
                p.sourceInfo.id,
                unsafe { p.sourceInfo.Anonymous.modeInfoIdx },
                unsafe { p.targetInfo.Anonymous.modeInfoIdx },
            )
        })
        .collect();

    for path in paths.iter_mut() {
        path.flags &= !DISPLAYCONFIG_PATH_ACTIVE;
    }

    let mut out_modes: Vec<DISPLAYCONFIG_MODE_INFO> = Vec::new();
    let mut remap: HashMap<u32, u32> = HashMap::new();

    let copy_mode = |idx: u32,
                     modes: &[DISPLAYCONFIG_MODE_INFO],
                     out: &mut Vec<DISPLAYCONFIG_MODE_INFO>,
                     remap: &mut HashMap<u32, u32>|
     -> u32 {
        if idx == INVALID_MODE || idx as usize >= modes.len() {
            return INVALID_MODE;
        }
        *remap.entry(idx).or_insert_with(|| {
            let mapped = out.len() as u32;
            out.push(modes[idx as usize]);
            mapped
        })
    };

    for want in desired {
        let Some(path) = paths.get_mut(want.path_index) else {
            continue;
        };
        let (was_active, old_source, src_mode, tgt_mode) = snapshot[want.path_index];
        let keep_modes = was_active && old_source == want.source_id;

        path.flags |= DISPLAYCONFIG_PATH_ACTIVE;
        path.sourceInfo.id = want.source_id;
        path.sourceInfo.adapterId = LUID {
            LowPart: path.targetInfo.adapterId.LowPart,
            HighPart: path.targetInfo.adapterId.HighPart,
        };

        if keep_modes {
            path.sourceInfo.Anonymous.modeInfoIdx =
                copy_mode(src_mode, modes, &mut out_modes, &mut remap);
            path.targetInfo.Anonymous.modeInfoIdx =
                copy_mode(tgt_mode, modes, &mut out_modes, &mut remap);
        } else {
            path.sourceInfo.Anonymous.modeInfoIdx = INVALID_MODE;
            path.targetInfo.Anonymous.modeInfoIdx = INVALID_MODE;
        }
    }
    out_modes
}

fn query_paths() -> Result<(Vec<DISPLAYCONFIG_PATH_INFO>, Vec<DISPLAYCONFIG_MODE_INFO>)> {
    // Plain QDC_ALL_PATHS keeps modeInfoIdx as flat indices into the modes
    // array, which we need to copy refresh/resolution for existing monitors.
    for _ in 0..4 {
        let mut path_count = 0u32;
        let mut mode_count = 0u32;
        let size_err =
            unsafe { GetDisplayConfigBufferSizes(QDC_ALL_PATHS, &mut path_count, &mut mode_count) };
        if size_err != ERROR_SUCCESS {
            bail!("GetDisplayConfigBufferSizes failed ({size_err})");
        }
        let mut paths = vec![unsafe { std::mem::zeroed() }; path_count as usize];
        let mut modes = vec![unsafe { std::mem::zeroed() }; mode_count as usize];
        let mut path_n = path_count;
        let mut mode_n = mode_count;
        let err = unsafe {
            QueryDisplayConfig(
                QDC_ALL_PATHS,
                &mut path_n,
                paths.as_mut_ptr(),
                &mut mode_n,
                modes.as_mut_ptr(),
                std::ptr::null_mut(),
            )
        };
        if err == ERROR_INSUFFICIENT_BUFFER {
            continue;
        }
        if err != ERROR_SUCCESS {
            bail!("QueryDisplayConfig failed ({err})");
        }
        paths.truncate(path_n as usize);
        modes.truncate(mode_n as usize);
        return Ok((paths, modes));
    }
    bail!("QueryDisplayConfig kept returning ERROR_INSUFFICIENT_BUFFER")
}

fn set_paths(paths: &[DISPLAYCONFIG_PATH_INFO], modes: &[DISPLAYCONFIG_MODE_INFO]) -> Result<()> {
    let modes_ptr = if modes.is_empty() {
        std::ptr::null()
    } else {
        modes.as_ptr()
    };
    let base = SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_SAVE_TO_DATABASE;

    // Prefer an exact apply that keeps supplied modes (refresh rates intact).
    let err = unsafe {
        SetDisplayConfig(
            paths.len() as u32,
            paths.as_ptr(),
            modes.len() as u32,
            modes_ptr,
            base,
        )
    };
    if err == ERROR_SUCCESS as i32 {
        return Ok(());
    }

    // Some new virtual paths need Windows to invent a mode; allow changes but
    // still pass preserved mode entries for existing monitors.
    let err2 = unsafe {
        SetDisplayConfig(
            paths.len() as u32,
            paths.as_ptr(),
            modes.len() as u32,
            modes_ptr,
            base | SDC_ALLOW_CHANGES,
        )
    };
    if err2 != ERROR_SUCCESS as i32 {
        bail!("could not apply extended desktop topology (SetDisplayConfig {err}, retry {err2})");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Devices::Display::DISPLAYCONFIG_MODE_INFO_TYPE_TARGET;

    fn blank_path(
        active: bool,
        source: u32,
        src_mode: u32,
        tgt_mode: u32,
    ) -> DISPLAYCONFIG_PATH_INFO {
        let mut path: DISPLAYCONFIG_PATH_INFO = unsafe { std::mem::zeroed() };
        if active {
            path.flags = DISPLAYCONFIG_PATH_ACTIVE;
        }
        path.sourceInfo.id = source;
        path.targetInfo.adapterId = LUID {
            LowPart: 1,
            HighPart: 0,
        };
        path.targetInfo.targetAvailable = 1;
        path.sourceInfo.Anonymous.modeInfoIdx = src_mode;
        path.targetInfo.Anonymous.modeInfoIdx = tgt_mode;
        path
    }

    #[test]
    fn preserves_modes_when_source_unchanged() {
        let mut paths = vec![
            blank_path(true, 0, 0, 1),
            blank_path(false, 0, INVALID_MODE, INVALID_MODE),
        ];
        let mut modes: Vec<DISPLAYCONFIG_MODE_INFO> = vec![unsafe { std::mem::zeroed() }; 2];
        modes[0].infoType = DISPLAYCONFIG_MODE_INFO_TYPE_TARGET;
        modes[1].infoType = DISPLAYCONFIG_MODE_INFO_TYPE_TARGET;
        let desired = vec![
            DesiredPath {
                path_index: 0,
                source_id: 0,
            },
            DesiredPath {
                path_index: 1,
                source_id: 1,
            },
        ];
        let out = apply_desired_preserving_modes(&mut paths, &modes, &desired);
        assert!(path_is_active(&paths[0]));
        assert!(path_is_active(&paths[1]));
        assert_eq!(unsafe { paths[0].sourceInfo.Anonymous.modeInfoIdx }, 0);
        assert_eq!(unsafe { paths[0].targetInfo.Anonymous.modeInfoIdx }, 1);
        assert_eq!(
            unsafe { paths[1].sourceInfo.Anonymous.modeInfoIdx },
            INVALID_MODE
        );
        assert_eq!(out.len(), 2);
    }

    #[test]
    fn invalidates_modes_when_source_reassigned() {
        let mut paths = vec![blank_path(true, 0, 0, 1)];
        let modes: Vec<DISPLAYCONFIG_MODE_INFO> = vec![unsafe { std::mem::zeroed() }; 2];
        let desired = vec![DesiredPath {
            path_index: 0,
            source_id: 2, // changed
        }];
        let out = apply_desired_preserving_modes(&mut paths, &modes, &desired);
        assert_eq!(paths[0].sourceInfo.id, 2);
        assert_eq!(
            unsafe { paths[0].sourceInfo.Anonymous.modeInfoIdx },
            INVALID_MODE
        );
        assert!(out.is_empty());
    }
}
