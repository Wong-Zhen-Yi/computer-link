//! The "Connect over" choice for each other computer, shared with it so the
//! two use the same route to reach each other, whichever one connects.
//!
//! Each choice records when it was made. The launcher sends its choice for a
//! host with every probe (`proto::RouteNote`), the host answers with the one
//! it holds for that viewer, and both keep the newer. The launcher and the
//! host process on one computer share `routes.json`, so a choice made on
//! either computer reaches the other at the next probe, even when only one of
//! them is hosting.

use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::lan::Route;
use crate::settings;

const FILE: &str = "routes.json";
const LOCK: &str = "routes.lock";

/// A route chosen for one computer, and when, in milliseconds since the Unix
/// epoch on the computer where it was chosen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Choice {
    pub route: Route,
    pub changed_ms: u64,
}

impl Choice {
    /// Wire-compatible choice for `proto::RouteNote` so older peers never fail
    /// to decode extensions following `RouteNote`.
    pub fn for_wire(self) -> Self {
        Self {
            route: self.route.for_wire(),
            changed_ms: self.changed_ms,
        }
    }
}

#[derive(Default, Serialize, Deserialize)]
struct Choices {
    #[serde(default)]
    peers: HashMap<String, Choice>,
}

/// All saved per-peer route choices, sorted by device name.
pub fn list() -> Vec<(String, Choice)> {
    let Ok(path) = path() else {
        return Vec::new();
    };
    let mut items: Vec<(String, Choice)> = read(&path).peers.into_iter().collect();
    items.sort_by(|a, b| a.0.cmp(&b.0));
    items
}

/// The choice saved for `peer`, a device's short name.
pub fn get(peer: &str) -> Option<Choice> {
    get_in(&path().ok()?, peer)
}

/// Saves `route` as this computer's choice for `peer`, made now.
pub fn choose(peer: &str, route: Route) -> Result<Choice> {
    let choice = Choice {
        route,
        changed_ms: now_ms(),
    };
    update_in(&path()?, peer, |_| Some(choice))?;
    Ok(choice)
}

/// Keeps the newer of the saved choice for `peer` and `theirs`, the choice
/// the other computer holds for this one, and returns it.
pub fn merge(peer: &str, theirs: Option<Choice>) -> Option<Choice> {
    let path = path().ok()?;
    match update_in(&path, peer, |mine| newer(mine, theirs)) {
        Ok(kept) => kept,
        Err(e) => {
            log::debug!("could not save the route for {peer}: {e:#}");
            newer(get_in(&path, peer), theirs)
        }
    }
}

/// [`merge`] off the async runtime, since it locks and writes a file.
pub async fn exchange(peer: String, theirs: Option<Choice>) -> Option<Choice> {
    tokio::task::spawn_blocking(move || merge(&peer, theirs))
        .await
        .ok()
        .flatten()
}

/// The more recent of two choices, keeping `mine` on a tie.
fn newer(mine: Option<Choice>, theirs: Option<Choice>) -> Option<Choice> {
    match (mine, theirs) {
        (Some(m), Some(t)) if t.changed_ms > m.changed_ms => Some(t),
        (Some(m), _) => Some(m),
        (None, t) => t,
    }
}

fn path() -> Result<PathBuf> {
    Ok(settings::data_dir()?.join(FILE))
}

fn key(peer: &str) -> String {
    peer.trim().to_ascii_lowercase()
}

fn read(path: &Path) -> Choices {
    fs::read(path)
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

fn get_in(path: &Path, peer: &str) -> Option<Choice> {
    read(path).peers.get(&key(peer)).copied()
}

/// Replaces the choice for `peer` with what `change` makes of it, under a
/// lock shared with this computer's other Computer Link processes, and
/// returns the new choice.
fn update_in(
    path: &Path,
    peer: &str,
    change: impl FnOnce(Option<Choice>) -> Option<Choice>,
) -> Result<Option<Choice>> {
    let dir = path.parent().context("missing data directory")?;
    fs::create_dir_all(dir)?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(dir.join(LOCK))?;
    lock.lock()?;
    let mut choices = read(path);
    let key = key(peer);
    let before = choices.peers.get(&key).copied();
    let after = change(before);
    if after != before {
        match after {
            Some(choice) => choices.peers.insert(key, choice),
            None => choices.peers.remove(&key),
        };
        settings::atomic_write(path, |f| Ok(serde_json::to_writer_pretty(f, &choices)?))?;
    }
    Ok(after)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(route: Route, changed_ms: u64) -> Choice {
        Choice { route, changed_ms }
    }

    #[test]
    fn newer_choice_wins_either_way() {
        let lan = at(Route::Lan, 20);
        let tailscale = at(Route::Tailscale, 10);
        assert_eq!(newer(Some(lan), Some(tailscale)), Some(lan));
        assert_eq!(newer(Some(tailscale), Some(lan)), Some(lan));
        assert_eq!(newer(None, Some(lan)), Some(lan));
        assert_eq!(newer(Some(lan), None), Some(lan));
        assert_eq!(newer(None, None), None);
    }

    #[test]
    fn a_tie_keeps_this_computers_choice() {
        let mine = at(Route::Lan, 5);
        assert_eq!(newer(Some(mine), Some(at(Route::Auto, 5))), Some(mine));
    }

    #[test]
    fn choices_are_saved_per_peer_ignoring_case() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join(FILE);
        let lan = at(Route::Lan, 7);
        update_in(&path, "Room-PC", |_| Some(lan))?;
        assert_eq!(get_in(&path, "room-pc"), Some(lan));
        assert_eq!(get_in(&path, "studio"), None);

        // An older choice from the other computer doesn't replace it; a newer one does.
        let older = update_in(&path, "room-pc", |m| newer(m, Some(at(Route::Auto, 3))))?;
        assert_eq!(older, Some(lan));
        let later = at(Route::Tailscale, 9);
        update_in(&path, "room-pc", |m| newer(m, Some(later)))?;
        assert_eq!(get_in(&path, "ROOM-PC"), Some(later));
        Ok(())
    }

    #[test]
    fn routes_are_stored_by_name() -> Result<()> {
        let json = serde_json::to_string(&at(Route::Tailscale, 1))?;
        assert_eq!(json, r#"{"route":"tailscale","changed_ms":1}"#);
        let local_wifi = serde_json::to_string(&at(Route::LocalWifi, 2))?;
        assert_eq!(local_wifi, r#"{"route":"local-wifi","changed_ms":2}"#);
        assert_eq!(at(Route::LocalWifi, 2).for_wire(), at(Route::Lan, 2));
        // A wire-downgraded tie keeps this computer's LocalWifi choice.
        assert_eq!(
            newer(Some(at(Route::LocalWifi, 2)), Some(at(Route::Lan, 2))),
            Some(at(Route::LocalWifi, 2))
        );
        Ok(())
    }
}
