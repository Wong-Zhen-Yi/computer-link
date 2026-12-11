//! Saved sets of displays, by name.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};

use super::TopologyPreset;
use super::order::Place;

/// Maximum length of a saved preset name.
const MAX_NAME: usize = 60;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PresetFile {
    pub presets: Vec<TopologyPreset>,
    pub active: String,
    /// Where each preset's displays go, by its name in lower case. Apart from
    /// `presets`, which other computers read in a fixed format. A preset saved
    /// before this was has none.
    pub places: BTreeMap<String, Vec<Place>>,
}

impl PresetFile {
    pub fn find(&self, name: &str) -> Option<&TopologyPreset> {
        self.presets
            .iter()
            .find(|preset| preset.name.eq_ignore_ascii_case(name))
    }

    pub fn places(&self, name: &str) -> &[Place] {
        self.places
            .get(&name.to_ascii_lowercase())
            .map_or(&[], Vec::as_slice)
    }

    /// Saves the displays in `places` as `name`, and makes it the active preset.
    pub fn put(&mut self, name: String, places: Vec<Place>, replace: bool) -> Result<()> {
        let preset = TopologyPreset {
            name: name.clone(),
            paths: places.iter().map(|place| place.path.clone()).collect(),
        };
        match self
            .presets
            .iter_mut()
            .find(|old| old.name.eq_ignore_ascii_case(&name))
        {
            Some(old) => {
                ensure!(replace, "A preset named \"{name}\" already exists.");
                *old = preset;
            }
            None => self.presets.push(preset),
        }
        self.places.insert(name.to_ascii_lowercase(), places);
        self.active = name;
        Ok(())
    }
}

pub fn path() -> Result<PathBuf> {
    Ok(crate::settings::data_dir()?.join("choose-monitor-presets.json"))
}

pub fn load(file: &Path) -> PresetFile {
    std::fs::read(file)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

pub fn store(file: &Path, presets: &PresetFile) -> Result<()> {
    if let Some(parent) = file.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(file, serde_json::to_vec_pretty(presets)?)?;
    Ok(())
}

pub fn valid_name(name: &str) -> Result<String> {
    let name = name.trim().to_owned();
    ensure!(
        !name.is_empty() && name.len() <= MAX_NAME,
        "Enter a preset name from 1 to {MAX_NAME} characters."
    );
    ensure!(
        !name.chars().any(|c| c.is_control()),
        "Preset names cannot contain control characters."
    );
    Ok(name)
}

/// Import Monitor Chooser `presets.xml` once when Computer Link has none yet.
#[cfg(windows)]
pub fn import_monitor_chooser_presets_if_empty() -> Result<usize> {
    let file = path()?;
    let mut presets = load(&file);
    if !presets.presets.is_empty() {
        return Ok(0);
    }
    let Some(local) = std::env::var_os("LOCALAPPDATA") else {
        return Ok(0);
    };
    let chooser = PathBuf::from(local)
        .join("Monitor Chooser")
        .join("presets.xml");
    let Ok(text) = std::fs::read_to_string(chooser) else {
        return Ok(0);
    };
    let imported = parse_monitor_chooser_presets_xml(&text);
    if imported.is_empty() {
        return Ok(0);
    }
    presets.presets = imported;
    store(&file, &presets)?;
    Ok(presets.presets.len())
}

/// Parses Monitor Chooser's presets.xml into topology presets.
#[cfg(any(windows, test))]
pub fn parse_monitor_chooser_presets_xml(text: &str) -> Vec<TopologyPreset> {
    // Minimal pull: <preset name="…"><path>…</path>…</preset>
    let mut presets = Vec::new();
    let mut rest = text;
    while let Some(start) = rest.find("<preset") {
        rest = &rest[start..];
        let Some(end) = rest.find("</preset>") else {
            break;
        };
        let block = &rest[..end + "</preset>".len()];
        rest = &rest[end + "</preset>".len()..];
        let name = attr_value(block, "name").unwrap_or_default();
        if name.is_empty() {
            continue;
        }
        let mut paths = Vec::new();
        let mut path_rest = block;
        while let Some(p0) = path_rest.find("<path>") {
            path_rest = &path_rest[p0 + "<path>".len()..];
            let Some(p1) = path_rest.find("</path>") else {
                break;
            };
            let path = path_rest[..p1].trim();
            if !path.is_empty() {
                paths.push(unescape(path));
            }
            path_rest = &path_rest[p1 + "</path>".len()..];
        }
        if !paths.is_empty() {
            presets.push(TopologyPreset { name, paths });
        }
    }
    presets
}

#[cfg(any(windows, test))]
pub fn attr_value(tag: &str, name: &str) -> Option<String> {
    let key = format!("{name}=\"");
    let start = tag.find(&key)? + key.len();
    let end = tag[start..].find('"')? + start;
    Some(unescape(&tag[start..end]))
}

/// Undoes XML escaping. Windows display paths are full of `&`.
#[cfg(any(windows, test))]
pub fn unescape(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preset_name_rejects_empty_and_long() {
        assert!(valid_name("").is_err());
        assert!(valid_name(&"x".repeat(MAX_NAME + 1)).is_err());
        assert_eq!(valid_name("  Gaming  ").unwrap(), "Gaming");
    }

    #[test]
    fn presets_saved_before_they_had_places_still_load() {
        let old = r#"{"presets":[{"name":"Desk","paths":["A"]}],"active":"Desk"}"#;
        let file: PresetFile = serde_json::from_str(old).unwrap();
        assert!(file.find("desk").is_some());
        assert!(file.places("desk").is_empty());
    }

    #[test]
    fn display_paths_are_unescaped() {
        let xml = r#"<preset name="A &amp; B"><path>\\?\DISPLAY#5&amp;1</path></preset>"#;
        let presets = parse_monitor_chooser_presets_xml(xml);
        assert_eq!(presets[0].name, "A & B");
        assert_eq!(presets[0].paths, [r"\\?\DISPLAY#5&1"]);
    }

    #[test]
    fn parses_monitor_chooser_presets_xml() {
        let xml = r#"
            <presets>
              <preset name="Focus"><path>\\?\DISPLAY#1</path></preset>
              <preset name="All"><path>\\?\DISPLAY#1</path><path>\\?\DISPLAY#2</path></preset>
            </presets>
        "#;
        let presets = parse_monitor_chooser_presets_xml(xml);
        assert_eq!(presets.len(), 2);
        assert_eq!(presets[0].name, "Focus");
        assert_eq!(presets[0].paths, vec![r"\\?\DISPLAY#1"]);
        assert_eq!(presets[1].paths.len(), 2);
    }
}
