//! Pure display-topology planning for auto-extending virtual monitors.
//!
//! Windows CCD glue lives in `windows_extend`; this module is OS-agnostic so
//! Linux CI can unit-test the layout rules.
#![cfg_attr(not(windows), allow(dead_code))]

/// One QueryDisplayConfig path, reduced to the fields the planner needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PathFact {
    pub path_index: usize,
    pub adapter_low: u32,
    pub adapter_high: i32,
    pub source_id: u32,
    pub target_id: u32,
    pub active: bool,
    pub target_available: bool,
    /// `DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_VIRTUAL` or `_WIRED`.
    pub indirect: bool,
}

/// How one path should look after an extend apply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesiredPath {
    pub path_index: usize,
    pub source_id: u32,
}

/// True when this output technology is an IddCx / virtual monitor.
pub fn is_indirect_tech(output_technology: i32) -> bool {
    // DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_WIRED = 16
    // DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_VIRTUAL = 17
    output_technology == 16 || output_technology == 17
}

fn target_key(fact: &PathFact) -> (u32, i32, u32) {
    (fact.adapter_low, fact.adapter_high, fact.target_id)
}

fn source_key(fact: &PathFact) -> (u32, i32, u32) {
    (fact.adapter_low, fact.adapter_high, fact.source_id)
}

/// Whether the current topology already extends every available target with no
/// clone groups that pin a virtual monitor to another screen.
pub fn already_extended(facts: &[PathFact]) -> bool {
    plan_extended_desktop(facts).is_none()
}

/// Active IddCx targets. A saved virtual count is not "extended" until at least
/// this many are on the desktop. Physical-only layouts report zero.
pub fn active_indirect_count(facts: &[PathFact]) -> usize {
    facts
        .iter()
        .filter(|fact| fact.indirect && fact.active && fact.target_available)
        .count()
}

/// True when every available target is extended and the saved virtual count is
/// actually on the desktop. A physical-only layout is not settled while
/// `expected_virtual` is still greater than zero: the new monitor may not have
/// arrived in CCD yet.
pub fn extension_settled(facts: &[PathFact], expected_virtual: u8) -> bool {
    already_extended(facts) && active_indirect_count(facts) >= expected_virtual as usize
}

/// Plan an extended desktop: every available target active on its own source.
///
/// Returns `None` when no CCD change is required. Otherwise returns the active
/// paths (path index + source id) to mark `DISPLAYCONFIG_PATH_ACTIVE`.
pub fn plan_extended_desktop(facts: &[PathFact]) -> Option<Vec<DesiredPath>> {
    if facts.is_empty() {
        return None;
    }

    let available: Vec<&PathFact> = facts.iter().filter(|f| f.target_available).collect();
    if available.is_empty() {
        return None;
    }

    // Prefer one path entry per available target (first wins). Physical
    // monitors first so they keep existing source ids when uncloning.
    let mut chosen: Vec<&PathFact> = Vec::new();
    let mut ordered: Vec<&PathFact> = available.clone();
    ordered.sort_by_key(|f| f.indirect);
    for fact in ordered {
        let key = target_key(fact);
        if chosen.iter().any(|c| target_key(c) == key) {
            continue;
        }
        chosen.push(fact);
    }

    let active_now: Vec<&PathFact> = facts.iter().filter(|f| f.active).collect();
    let mut cloned = false;
    for fact in &active_now {
        let sk = source_key(fact);
        let group: Vec<&PathFact> = active_now
            .iter()
            .copied()
            .filter(|f| source_key(f) == sk)
            .collect();
        if group.len() > 1 && group.iter().any(|f| f.indirect) {
            cloned = true;
            break;
        }
    }

    let active_targets: Vec<(u32, i32, u32)> = active_now.iter().map(|f| target_key(f)).collect();
    let missing = chosen
        .iter()
        .any(|f| !active_targets.iter().any(|t| *t == target_key(f)));

    if !cloned && !missing {
        // Already one active path per available target, no virtual-in-clone.
        return None;
    }

    // Assign unique source ids on the same adapter. Keep an existing source id
    // when this target should remain the owner of that source.
    let mut next_source_by_adapter: std::collections::HashMap<(u32, i32), u32> =
        std::collections::HashMap::new();
    for fact in facts {
        let adapter = (fact.adapter_low, fact.adapter_high);
        let entry = next_source_by_adapter.entry(adapter).or_insert(0);
        *entry = (*entry).max(fact.source_id.saturating_add(1));
    }

    let mut desired = Vec::with_capacity(chosen.len());
    let mut used_sources: std::collections::HashSet<(u32, i32, u32)> =
        std::collections::HashSet::new();

    for fact in chosen {
        let adapter = (fact.adapter_low, fact.adapter_high);
        let sk = source_key(fact);
        let group: Vec<&PathFact> = active_now
            .iter()
            .copied()
            .filter(|f| source_key(f) == sk)
            .collect();
        let keep_source = if !fact.active || used_sources.contains(&sk) {
            false
        } else if group.len() <= 1 {
            true
        } else {
            // Clone group: keep the shared source on the first non-indirect
            // member (or the first member if every path is virtual).
            let keeper = group
                .iter()
                .find(|f| !f.indirect)
                .or_else(|| group.first())
                .map(|f| f.path_index);
            keeper == Some(fact.path_index)
        };

        let source_id = if keep_source {
            fact.source_id
        } else {
            let next = next_source_by_adapter.get_mut(&adapter).expect("adapter");
            let id = *next;
            *next = next.saturating_add(1);
            id
        };
        used_sources.insert((adapter.0, adapter.1, source_id));
        desired.push(DesiredPath {
            path_index: fact.path_index,
            source_id,
        });
    }

    Some(desired)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fact(
        path_index: usize,
        adapter: u32,
        source: u32,
        target: u32,
        active: bool,
        available: bool,
        indirect: bool,
    ) -> PathFact {
        PathFact {
            path_index,
            adapter_low: adapter,
            adapter_high: 0,
            source_id: source,
            target_id: target,
            active,
            target_available: available,
            indirect,
        }
    }

    #[test]
    fn already_extended_when_each_target_has_its_own_source() {
        let facts = vec![
            fact(0, 1, 0, 10, true, true, false),
            fact(1, 1, 1, 11, true, true, true),
        ];
        assert!(plan_extended_desktop(&facts).is_none());
        assert!(already_extended(&facts));
    }

    #[test]
    fn activates_available_inactive_virtual_target() {
        let facts = vec![
            fact(0, 1, 0, 10, true, true, false),
            fact(1, 1, 0, 11, false, true, true),
        ];
        let plan = plan_extended_desktop(&facts).expect("needs change");
        assert_eq!(plan.len(), 2);
        let virtual_path = plan.iter().find(|p| p.path_index == 1).unwrap();
        assert_ne!(virtual_path.source_id, 0);
        let primary = plan.iter().find(|p| p.path_index == 0).unwrap();
        assert_eq!(primary.source_id, 0);
    }

    #[test]
    fn unclones_virtual_sharing_source_with_physical() {
        let facts = vec![
            fact(0, 1, 0, 10, true, true, false),
            fact(1, 1, 0, 11, true, true, true),
        ];
        let plan = plan_extended_desktop(&facts).expect("clone must split");
        assert_eq!(plan.len(), 2);
        let a = plan.iter().find(|p| p.path_index == 0).unwrap();
        let b = plan.iter().find(|p| p.path_index == 1).unwrap();
        assert_ne!(a.source_id, b.source_id);
    }

    #[test]
    fn ignores_unavailable_targets() {
        let facts = vec![
            fact(0, 1, 0, 10, true, true, false),
            fact(1, 1, 1, 11, false, false, true),
        ];
        assert!(plan_extended_desktop(&facts).is_none());
    }

    #[test]
    fn physical_layout_is_not_settled_while_a_virtual_is_expected() {
        let facts = vec![fact(0, 1, 0, 10, true, true, false)];
        assert!(already_extended(&facts));
        assert!(!extension_settled(&facts, 1));
        assert!(extension_settled(&facts, 0));
    }

    #[test]
    fn settled_once_the_expected_virtual_is_active() {
        let facts = vec![
            fact(0, 1, 0, 10, true, true, false),
            fact(1, 1, 1, 11, true, true, true),
        ];
        assert!(extension_settled(&facts, 1));
        assert!(!extension_settled(&facts, 2));
    }

    #[test]
    fn is_indirect_tech_matches_iddcx_values() {
        assert!(is_indirect_tech(16));
        assert!(is_indirect_tech(17));
        assert!(!is_indirect_tech(5)); // HDMI
        assert!(!is_indirect_tech(0));
    }
}
