//! Force Windows to extend newly created Virtual Display Driver monitors.
//!
//! After VDD creates a target, Windows often leaves it inactive or cloned.
//! Choose Monitor then shows a "pending" panel until something activates it.
//! This module is that something: QueryDisplayConfig → plan → SetDisplayConfig.

use std::time::Duration;

use anyhow::{Result, bail};

use windows_sys::Win32::Devices::Display::{
    DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO, GetDisplayConfigBufferSizes, QDC_ALL_PATHS,
    QueryDisplayConfig, SDC_ALLOW_CHANGES, SDC_APPLY, SDC_SAVE_TO_DATABASE, SDC_TOPOLOGY_EXTEND,
    SDC_USE_SUPPLIED_DISPLAY_CONFIG, SetDisplayConfig,
};
use windows_sys::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, LUID};
use windows_sys::Win32::Graphics::Gdi::{
    DISPLAYCONFIG_PATH_ACTIVE, DISPLAYCONFIG_PATH_MODE_IDX_INVALID,
};

use super::extend_plan::{self, DesiredPath, PathFact};

const POLL_ATTEMPTS: usize = 20;
const POLL_GAP: Duration = Duration::from_millis(250);

/// Ensure every available monitor path is active on its own extended source.
///
/// Soft-fails by returning `Err` — callers must not undo the VDD count change.
pub(super) fn ensure_virtual_displays_extended(_expected_virtual: u8) -> Result<usize> {
    // Cheap first pass: ask Windows for the last extend topology.
    let _ = unsafe {
        SetDisplayConfig(
            0,
            std::ptr::null(),
            0,
            std::ptr::null(),
            SDC_APPLY | SDC_TOPOLOGY_EXTEND,
        )
    };

    let mut activated_total = 0usize;
    for attempt in 0..POLL_ATTEMPTS {
        let (mut paths, modes) = query_paths()?;
        let facts = path_facts(&paths);
        let Some(desired) = extend_plan::plan_extended_desktop(&facts) else {
            if attempt == 0 && activated_total == 0 {
                // Topology may still be settling after setcount; wait once.
                std::thread::sleep(POLL_GAP);
                continue;
            }
            return Ok(activated_total);
        };

        let before = paths.iter().filter(|p| path_is_active(p)).count();
        apply_desired(&mut paths, &desired);
        set_paths(&paths, &modes)?;
        let after_paths = query_paths().map(|(p, _)| p).unwrap_or_default();
        let after = after_paths.iter().filter(|p| path_is_active(p)).count();
        if after > before {
            activated_total += after - before;
        }

        let facts_after = path_facts(&after_paths);
        if extend_plan::already_extended(&facts_after) {
            return Ok(activated_total);
        }
        std::thread::sleep(POLL_GAP);
    }

    let (paths, _) = query_paths()?;
    if extend_plan::already_extended(&path_facts(&paths)) {
        return Ok(activated_total);
    }
    bail!(
        "Windows did not extend the new virtual display in time. Open Settings → System → Display and set Multiple displays to Extend."
    )
}

/// How many available indirect (IddCx) targets are still inactive.
pub(super) fn inactive_indirect_count() -> usize {
    let Ok((paths, _)) = query_paths() else {
        return 0;
    };
    path_facts(&paths)
        .into_iter()
        .filter(|f| f.indirect && f.target_available && !f.active)
        .count()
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

fn apply_desired(paths: &mut [DISPLAYCONFIG_PATH_INFO], desired: &[DesiredPath]) {
    for path in paths.iter_mut() {
        path.flags &= !DISPLAYCONFIG_PATH_ACTIVE;
        unsafe {
            path.sourceInfo.Anonymous.modeInfoIdx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
            path.targetInfo.Anonymous.modeInfoIdx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
        }
    }
    for want in desired {
        let Some(path) = paths.get_mut(want.path_index) else {
            continue;
        };
        path.flags |= DISPLAYCONFIG_PATH_ACTIVE;
        path.sourceInfo.id = want.source_id;
        // Keep the path's target adapter; source adapter must match for CCD.
        path.sourceInfo.adapterId = LUID {
            LowPart: path.targetInfo.adapterId.LowPart,
            HighPart: path.targetInfo.adapterId.HighPart,
        };
        unsafe {
            path.sourceInfo.Anonymous.modeInfoIdx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
            path.targetInfo.Anonymous.modeInfoIdx = DISPLAYCONFIG_PATH_MODE_IDX_INVALID;
        }
    }
}

fn query_paths() -> Result<(Vec<DISPLAYCONFIG_PATH_INFO>, Vec<DISPLAYCONFIG_MODE_INFO>)> {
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
    // With invalid mode indices, pass an empty mode array and let Windows fill
    // source/target modes under SDC_ALLOW_CHANGES.
    let _ = modes;
    let err = unsafe {
        SetDisplayConfig(
            paths.len() as u32,
            paths.as_ptr(),
            0,
            std::ptr::null(),
            SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG | SDC_ALLOW_CHANGES | SDC_SAVE_TO_DATABASE,
        )
    };
    if err != ERROR_SUCCESS as i32 {
        // Fall back: retry including the original mode array (some builds prefer it).
        let err2 = unsafe {
            SetDisplayConfig(
                paths.len() as u32,
                paths.as_ptr(),
                modes.len() as u32,
                if modes.is_empty() {
                    std::ptr::null()
                } else {
                    modes.as_ptr()
                },
                SDC_APPLY
                    | SDC_USE_SUPPLIED_DISPLAY_CONFIG
                    | SDC_ALLOW_CHANGES
                    | SDC_SAVE_TO_DATABASE,
            )
        };
        if err2 != ERROR_SUCCESS as i32 {
            bail!(
                "could not apply extended desktop topology (SetDisplayConfig {err}, retry {err2})"
            );
        }
    }
    Ok(())
}
