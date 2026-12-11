//! Where displays were put: the order saved with a preset and, on Linux, the
//! one last kept. Windows has its own in `windows/layout.rs`.

#[cfg(target_os = "linux")]
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::{DisplayPosition, TopologyMonitor};

/// One display's place on the desktop, and the size it had there.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Place {
    pub path: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

type Rect = (i32, i32, i32, i32);

impl Place {
    fn at(&self, x: i32, y: i32) -> Rect {
        (x, y, self.width as i32, self.height as i32)
    }

    fn is(&self, path: &str) -> bool {
        self.path.eq_ignore_ascii_case(path)
    }
}

/// The displays that are on.
pub fn places(monitors: &[TopologyMonitor]) -> Vec<Place> {
    monitors
        .iter()
        .filter(|m| m.active)
        .map(|m| Place {
            path: m.path.clone(),
            x: m.x,
            y: m.y,
            width: m.width,
            height: m.height,
        })
        .collect()
}

fn find<'a>(places: &'a [Place], path: &str) -> Option<&'a Place> {
    places.iter().find(|place| place.is(path))
}

/// Puts `displays` where `saved` has them. When those are other displays, or
/// other sizes, the gaps are closed and nothing is left overlapping. A display
/// that was not saved goes to the right.
pub fn fit(displays: &[Place], saved: &[Place]) -> Vec<DisplayPosition> {
    let to = |path: &str, x, y| DisplayPosition {
        path: path.into(),
        x,
        y,
    };
    let same = displays.len() == saved.len()
        && displays.iter().all(|now| {
            find(saved, &now.path)
                .is_some_and(|then| (then.width, then.height) == (now.width, now.height))
        });
    if same {
        // A gap or a mirrored display was meant to be there.
        return displays
            .iter()
            .filter_map(|now| find(saved, &now.path).map(|at| to(&now.path, at.x, at.y)))
            .collect();
    }

    let (mut known, unknown): (Vec<_>, Vec<_>) = displays
        .iter()
        .map(|now| (now, find(saved, &now.path)))
        .partition(|(_, then)| then.is_some());
    known.sort_by_key(|(_, then)| then.map(|then| (then.x, then.y)));

    let mut placed: Vec<Rect> = Vec::new();
    let mut result = Vec::new();
    while !known.is_empty() {
        // One that still fits where it was goes first, so that moving another
        // never takes its place.
        let next = known
            .iter()
            .position(|(now, then)| {
                then.is_some_and(|then| {
                    let wanted = now.at(then.x, then.y);
                    super::place_rect(wanted, &placed) == wanted
                        && placed
                            .iter()
                            .any(|other| super::rects_touch(wanted, *other))
                })
            })
            .unwrap_or(0);
        let (now, then) = known.remove(next);
        let then = then.expect("only saved displays are in this list");
        let wanted = now.at(then.x, then.y);
        let rect = if placed.is_empty() {
            wanted
        } else {
            super::place_rect(wanted, &placed)
        };
        placed.push(rect);
        result.push(to(&now.path, rect.0, rect.1));
    }
    for (now, _) in unknown {
        let edge = placed.iter().map(|r| r.0.saturating_add(r.2)).max();
        let wanted = now.at(edge.unwrap_or(0), 0);
        let rect = if placed.is_empty() {
            wanted
        } else {
            super::place_rect(wanted, &placed)
        };
        placed.push(rect);
        result.push(to(&now.path, rect.0, rect.1));
    }
    result
}

/// What to remember now that the displays in `now` are on and those in `off`
/// are connected but off. While some are off the others may have closed the
/// gap, so what was saved stands, unless a person `arranged` them.
#[cfg(target_os = "linux")]
pub fn merge(saved: &[Place], now: &[Place], off: &[&str], arranged: bool) -> Vec<Place> {
    let partial = saved
        .iter()
        .any(|then| off.iter().any(|path| then.is(path)));
    // The X desktop starts at (0, 0) whichever displays are on, so line up
    // what is on now with the same displays as they were saved.
    let pairs: Vec<_> = now
        .iter()
        .filter_map(|now| find(saved, &now.path).map(|then| (then, now)))
        .collect();
    let shift = |axis: fn(&Place) -> i32| {
        let then = pairs.iter().map(|(then, _)| axis(then)).min();
        let now = pairs.iter().map(|(_, now)| axis(now)).min();
        then.unwrap_or(0).saturating_sub(now.unwrap_or(0))
    };
    let (dx, dy) = (shift(|place| place.x), shift(|place| place.y));

    let mut merged = saved.to_vec();
    for place in now {
        let moved = Place {
            x: place.x.saturating_add(dx),
            y: place.y.saturating_add(dy),
            ..place.clone()
        };
        match merged.iter_mut().find(|then| then.is(&place.path)) {
            Some(_) if partial && !arranged => {}
            Some(then) => *then = moved,
            None => merged.push(moved),
        }
    }
    merged
}

#[cfg(target_os = "linux")]
pub fn path() -> anyhow::Result<PathBuf> {
    Ok(crate::settings::data_dir()?.join("choose-monitor-layout.json"))
}

#[cfg(target_os = "linux")]
pub fn load(file: &Path) -> Vec<Place> {
    std::fs::read(file)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

#[cfg(target_os = "linux")]
pub fn store(file: &Path, places: &[Place]) -> anyhow::Result<()> {
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(file, serde_json::to_vec_pretty(places)?)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn place(path: &str, x: i32, width: u32) -> Place {
        Place {
            path: path.into(),
            x,
            y: 0,
            width,
            height: 1080,
        }
    }

    fn xs(positions: &[DisplayPosition]) -> Vec<(&str, i32)> {
        let mut xs: Vec<_> = positions.iter().map(|p| (p.path.as_str(), p.x)).collect();
        xs.sort_unstable();
        xs
    }

    #[test]
    fn the_same_displays_go_exactly_where_they_were() {
        // With a gap, and C mirroring A.
        let saved = [
            place("A", 2000, 1920),
            place("B", 0, 1920),
            place("C", 2000, 1920),
        ];
        let now = [
            place("A", 0, 1920),
            place("B", 1920, 1920),
            place("C", 3840, 1920),
        ];
        assert_eq!(xs(&fit(&now, &saved)), [("A", 2000), ("B", 0), ("C", 2000)]);
    }

    #[test]
    fn fewer_displays_close_the_gap() {
        let saved = [
            place("A", 3840, 1920),
            place("B", 1920, 1920),
            place("C", 0, 1920),
        ];
        let now = [place("A", 0, 1920), place("C", 1920, 1920)];
        assert_eq!(xs(&fit(&now, &saved)), [("A", 1920), ("C", 0)]);
    }

    #[test]
    fn a_display_that_grew_pushes_the_next_one_along() {
        let saved = [place("A", 0, 1920), place("B", 1920, 1920)];
        let now = [place("A", 0, 2560), place("B", 2560, 1920)];
        assert_eq!(xs(&fit(&now, &saved)), [("A", 0), ("B", 2560)]);
    }

    #[test]
    fn an_unknown_display_goes_to_the_right() {
        let saved = [place("A", 1920, 1920), place("B", 0, 1920)];
        let now = [
            place("new", 0, 1920),
            place("A", 0, 1920),
            place("B", 0, 1920),
        ];
        assert_eq!(
            xs(&fit(&now, &saved)),
            [("A", 1920), ("B", 0), ("new", 3840)]
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_display_that_is_off_keeps_its_place() {
        let saved = [
            place("A", 0, 1920),
            place("B", 1920, 1920),
            place("C", 3840, 1920),
        ];
        // A was turned off, so X moved the others to its start.
        let now = [place("B", 0, 1920), place("C", 1920, 1920)];
        assert_eq!(merge(&saved, &now, &["A"], false), saved);
        // Then B and C were swapped.
        let now = [place("B", 1920, 1920), place("C", 0, 1920)];
        let merged = merge(&saved, &now, &["A"], true);
        let x = |path| find(&merged, path).unwrap().x;
        assert_eq!((x("A"), x("C"), x("B")), (0, 1920, 3840));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn all_displays_on_replaces_what_was_saved() {
        let saved = [place("A", 0, 1920), place("B", 1920, 1920)];
        let now = [place("A", 1920, 1920), place("B", 0, 1920)];
        assert_eq!(merge(&saved, &now, &[], false), now);

        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("new/order.json");
        assert!(load(&file).is_empty());
        store(&file, &now).unwrap();
        assert_eq!(load(&file), now);
    }
}
