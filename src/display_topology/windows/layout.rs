//! Remembered monitor geometry across enable/disable cycles.

use std::collections::HashMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use windows_sys::Win32::Devices::Display::{
    DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE, DISPLAYCONFIG_PATH_INFO,
};

use super::super::presets::{attr_value, unescape};
use super::config::{Configuration, Monitor, PathExt, source_mode_index};

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Entry {
    path: String,
    x: i32,
    y: i32,
    width: i32,
    height: i32,
    primary: bool,
    rotation: u32,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct LayoutFile {
    displays: Vec<Entry>,
}

pub struct LayoutStore {
    entries: HashMap<String, Entry>,
}

impl LayoutStore {
    pub fn load() -> Self {
        let mut store = Self {
            entries: HashMap::new(),
        };
        if let Ok(path) = layout_path()
            && let Ok(bytes) = std::fs::read(&path)
            && let Ok(file) = serde_json::from_slice::<LayoutFile>(&bytes)
        {
            for entry in file.displays {
                if entry.width > 0 && entry.height > 0 && !entry.path.is_empty() {
                    store.entries.insert(entry.path.to_ascii_lowercase(), entry);
                }
            }
        }
        if store.entries.is_empty() {
            import_monitor_chooser_layout(&mut store);
        }
        store.drop_escaped();
        store
    }

    #[cfg(test)]
    pub fn remembering(displays: &[(&str, i32)]) -> Self {
        let entries = displays.iter().map(|&(path, x)| {
            let entry = Entry {
                path: path.into(),
                x,
                y: 0,
                width: 1920,
                height: 1080,
                primary: x == 0,
                rotation: 1,
            };
            (path.to_owned(), entry)
        });
        Self {
            entries: entries.collect(),
        }
    }

    /// The Monitor Chooser import once kept paths as XML spells them. Such an
    /// entry matches no display, so it looked like one that is always off, and
    /// nothing after it was remembered.
    fn drop_escaped(&mut self) {
        let escaped: Vec<_> = self
            .entries
            .keys()
            .filter(|key| key.contains("&amp;"))
            .cloned()
            .collect();
        for key in escaped {
            let Some(mut entry) = self.entries.remove(&key) else {
                continue;
            };
            entry.path = unescape(&entry.path);
            let primary = entry.primary && !self.entries.values().any(|e| e.primary);
            let kept = self.entries.entry(unescape(&key)).or_insert(entry);
            kept.primary = primary || kept.primary;
        }
    }

    /// Puts displays at explicit desktop origins. Not saved until
    /// [`save`](Self::save).
    pub fn set_positions(&mut self, connected: &[Monitor], positions: &[(String, i32, i32)]) {
        let wanted: HashMap<String, (i32, i32)> = positions
            .iter()
            .map(|(path, x, y)| (path.to_ascii_lowercase(), (*x, *y)))
            .collect();
        for monitor in connected
            .iter()
            .filter(|m| m.active && !m.device_path.is_empty())
        {
            let key = monitor.device_path.to_ascii_lowercase();
            let Some(&(x, y)) = wanted.get(&key) else {
                continue;
            };
            let previous = self.entries.get(&key).cloned();
            self.entries.insert(
                key,
                Entry {
                    path: monitor.device_path.clone(),
                    x,
                    y,
                    width: monitor.width.max(1) as i32,
                    height: monitor.height.max(1) as i32,
                    primary: monitor.primary,
                    rotation: if (1..=4).contains(&monitor.rotation) {
                        monitor.rotation
                    } else {
                        previous.map(|p| p.rotation).unwrap_or(1)
                    },
                },
            );
        }
    }

    pub fn capture(&mut self, connected: &[Monitor]) {
        let active: Vec<_> = connected
            .iter()
            .filter(|m| m.active && m.width > 0 && m.height > 0 && !m.device_path.is_empty())
            .collect();
        let anchor = active.iter().find(|m| {
            self.entries
                .contains_key(&m.device_path.to_ascii_lowercase())
        });
        let offset = anchor
            .and_then(|m| {
                let remembered = self.entries.get(&m.device_path.to_ascii_lowercase())?;
                Some((remembered.x - m.x, remembered.y - m.y))
            })
            .unwrap_or((0, 0));
        let primary_present = !self.entries.values().any(|e| e.primary)
            || active.iter().any(|m| {
                self.entries
                    .get(&m.device_path.to_ascii_lowercase())
                    .is_some_and(|e| e.primary)
            });
        let partial = self.entries.keys().any(|identity| {
            !active
                .iter()
                .any(|m| m.device_path.eq_ignore_ascii_case(identity))
        });
        for monitor in &active {
            let key = monitor.device_path.to_ascii_lowercase();
            let previous = self.entries.get(&key).cloned();
            let (x, y) = if partial && let Some(prev) = &previous {
                (prev.x, prev.y)
            } else {
                (monitor.x + offset.0, monitor.y + offset.1)
            };
            self.entries.insert(
                key,
                Entry {
                    path: monitor.device_path.clone(),
                    x,
                    y,
                    width: monitor.width as i32,
                    height: monitor.height as i32,
                    primary: if primary_present {
                        monitor.primary
                    } else {
                        previous.is_some_and(|p| p.primary)
                    },
                    rotation: if (1..=4).contains(&monitor.rotation) {
                        monitor.rotation
                    } else {
                        1
                    },
                },
            );
        }
        self.save();
    }

    pub fn save(&self) {
        let Ok(path) = layout_path() else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let file = LayoutFile {
            displays: self.entries.values().cloned().collect(),
        };
        if let Ok(bytes) = serde_json::to_vec_pretty(&file) {
            let _ = std::fs::write(path, bytes);
        }
    }

    /// Place sources using remembered positions, closing gaps.
    pub fn apply(&self, plan: &Configuration, connected: &[Monitor]) -> Configuration {
        let identities: HashMap<_, _> = connected.iter().map(|m| (m.id, m)).collect();
        let mut paths = plan.paths.clone();
        let mut modes = plan.modes.clone();
        type SourceKey = (i32, i32, u32);
        type RectBounds = (i32, i32, i32, i32);
        let mut preferred: HashMap<SourceKey, RectBounds> = HashMap::new();
        let mut primary_sources = Vec::new();

        for path in paths.iter_mut() {
            let Some(monitor) = identities.get(&path.target_id()) else {
                continue;
            };
            if monitor.device_path.is_empty() {
                continue;
            }
            let Some(remembered) = self.entries.get(&monitor.device_path.to_ascii_lowercase())
            else {
                continue;
            };
            let mut index = source_mode_index(path);
            if index as usize >= modes.len() {
                index = modes.len() as u32;
                let mut mode = DISPLAYCONFIG_MODE_INFO {
                    infoType: DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE,
                    adapterId: path.sourceInfo.adapterId,
                    id: path.sourceInfo.id,
                    ..Default::default()
                };
                mode.Anonymous.sourceMode.width = remembered.width as u32;
                mode.Anonymous.sourceMode.height = remembered.height as u32;
                mode.Anonymous.sourceMode.position.x = remembered.x;
                mode.Anonymous.sourceMode.position.y = remembered.y;
                mode.Anonymous.sourceMode.pixelFormat = 4;
                modes.push(mode);
                path.set_source_mode(index);
                path.targetInfo.rotation = remembered.rotation as i32;
            }
            let source = unsafe { modes[index as usize].Anonymous.sourceMode };
            preferred.insert(
                path.source_key(),
                (
                    remembered.x,
                    remembered.y,
                    source.width as i32,
                    source.height as i32,
                ),
            );
            if remembered.primary {
                primary_sources.push(path.source_key());
            }
        }

        let sources: Vec<DISPLAYCONFIG_PATH_INFO> = {
            let mut seen = std::collections::HashSet::new();
            paths
                .iter()
                .filter(|p| {
                    let key = p.source_key();
                    (source_mode_index(p) as usize) < modes.len() && seen.insert(key)
                })
                .copied()
                .collect()
        };
        if sources.is_empty() {
            return Configuration { paths, modes };
        }

        let primary_key = sources
            .iter()
            .find(|p| primary_sources.contains(&p.source_key()))
            .or_else(|| {
                sources.iter().find(|p| {
                    let idx = source_mode_index(p) as usize;
                    let source = unsafe { modes[idx].Anonymous.sourceMode };
                    source.position.x == 0 && source.position.y == 0
                })
            })
            .map(|p| p.source_key())
            .unwrap_or_else(|| sources[0].source_key());
        let origin = preferred.get(&primary_key).copied().unwrap_or_else(|| {
            let path = sources
                .iter()
                .find(|p| p.source_key() == primary_key)
                .unwrap_or(&sources[0]);
            let source = unsafe { modes[source_mode_index(path) as usize].Anonymous.sourceMode };
            (
                source.position.x,
                source.position.y,
                source.width as i32,
                source.height as i32,
            )
        });

        let mut placed: Vec<(i32, i32, i32, i32)> = Vec::new();
        let mut ordered = sources;
        ordered.sort_by_key(|p| {
            let is_primary = p.source_key() == primary_key;
            let x = preferred
                .get(&p.source_key())
                .map(|r| r.0)
                .unwrap_or(i32::MAX);
            (!is_primary, x)
        });
        for path in ordered {
            let index = source_mode_index(&path) as usize;
            let source = unsafe { modes[index].Anonymous.sourceMode };
            let desired = preferred.get(&path.source_key()).copied().unwrap_or((
                source.position.x,
                source.position.y,
                source.width as i32,
                source.height as i32,
            ));
            let desired = (
                desired.0 - origin.0,
                desired.1 - origin.1,
                desired.2,
                desired.3,
            );
            let result = if placed.is_empty() {
                (0, 0, desired.2, desired.3)
            } else {
                place(desired, &placed)
            };
            modes[index].Anonymous.sourceMode.position.x = result.0;
            modes[index].Anonymous.sourceMode.position.y = result.1;
            placed.push(result);
        }

        Configuration { paths, modes }
    }
}

fn layout_path() -> anyhow::Result<PathBuf> {
    Ok(crate::settings::data_dir()?.join("choose-monitor-layout.json"))
}

/// One-time import of Monitor Chooser `layout.xml` when Computer Link has none yet.
fn import_monitor_chooser_layout(store: &mut LayoutStore) {
    let Some(local) = std::env::var_os("LOCALAPPDATA") else {
        return;
    };
    let path = PathBuf::from(local)
        .join("Monitor Chooser")
        .join("layout.xml");
    let Ok(text) = std::fs::read_to_string(path) else {
        return;
    };
    for entry in parse_monitor_chooser_layout_xml(&text) {
        store.entries.insert(entry.path.to_ascii_lowercase(), entry);
    }
    if !store.entries.is_empty() {
        store.save();
    }
}

fn parse_monitor_chooser_layout_xml(text: &str) -> Vec<Entry> {
    let mut entries = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("<display") {
        rest = &rest[start..];
        let Some(end_rel) = rest.find('>') else {
            break;
        };
        let tag = &rest[..=end_rel];
        rest = &rest[end_rel + 1..];
        let path = attr_value(tag, "path").unwrap_or_default();
        let width = attr_value(tag, "width")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        let height = attr_value(tag, "height")
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
        if path.is_empty() || width <= 0 || height <= 0 {
            continue;
        }
        entries.push(Entry {
            path,
            x: attr_value(tag, "x")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0),
            y: attr_value(tag, "y")
                .and_then(|v| v.parse().ok())
                .unwrap_or(0),
            width,
            height,
            primary: attr_value(tag, "primary")
                .map(|v| v.eq_ignore_ascii_case("true"))
                .unwrap_or(false),
            rotation: attr_value(tag, "rotation")
                .and_then(|v| v.parse().ok())
                .unwrap_or(1),
        });
    }
    entries
}

fn place(desired: (i32, i32, i32, i32), placed: &[(i32, i32, i32, i32)]) -> (i32, i32, i32, i32) {
    let (dx, dy, dw, dh) = desired;
    let mut candidates = vec![desired];
    for &(nx, ny, nw, nh) in placed {
        let y = (ny - dh + 1).max(dy.min(ny + nh - 1));
        let x = (nx - dw + 1).max(dx.min(nx + nw - 1));
        candidates.push((nx + nw, y, dw, dh));
        candidates.push((nx - dw, y, dw, dh));
        candidates.push((x, ny + nh, dw, dh));
        candidates.push((x, ny - dh, dw, dh));
    }
    candidates
        .into_iter()
        .filter(|c| {
            !placed.iter().any(|n| intersects(*c, *n)) && placed.iter().any(|n| touches(*c, *n))
        })
        .min_by_key(|c| (c.0 as i64 - dx as i64).abs() + (c.1 as i64 - dy as i64).abs())
        .unwrap_or(desired)
}

fn intersects(a: (i32, i32, i32, i32), b: (i32, i32, i32, i32)) -> bool {
    a.0 < b.0 + b.2 && a.0 + a.2 > b.0 && a.1 < b.1 + b.3 && a.1 + a.3 > b.1
}

fn touches(a: (i32, i32, i32, i32), b: (i32, i32, i32, i32)) -> bool {
    ((a.0 + a.2 == b.0 || a.0 == b.0 + b.2) && a.1 < b.1 + b.3 && a.1 + a.3 > b.1)
        || ((a.1 + a.3 == b.1 || a.1 == b.1 + b.3) && a.0 < b.0 + b.2 && a.0 + a.2 > b.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn place_closes_gap_beside_neighbor() {
        let placed = [(0, 0, 1920, 1080)];
        let at = place((2000, 0, 1920, 1080), &placed);
        assert_eq!(at, (1920, 0, 1920, 1080));
    }

    #[test]
    fn imported_paths_are_unescaped_and_old_ones_are_mended() {
        let xml =
            r#"<display path="\\?\A#5&amp;1" x="0" y="0" width="9" height="9" primary="true"/>"#;
        assert_eq!(parse_monitor_chooser_layout_xml(xml)[0].path, r"\\?\A#5&1");

        let mut store = LayoutStore::remembering(&[("a&1", 1920), ("a&amp;1", 0), ("b&amp;1", 5)]);
        store.drop_escaped();
        let mut paths: Vec<_> = store.entries.keys().map(String::as_str).collect();
        paths.sort_unstable();
        assert_eq!(paths, ["a&1", "b&1"]);
        let kept = &store.entries["a&1"];
        assert_eq!((kept.x, kept.primary), (1920, true));
        assert_eq!(store.entries["b&1"].path, "b&1");
    }

    #[test]
    fn touches_edges() {
        assert!(touches((0, 0, 10, 10), (10, 0, 10, 10)));
        assert!(!touches((0, 0, 10, 10), (11, 0, 10, 10)));
    }
}
