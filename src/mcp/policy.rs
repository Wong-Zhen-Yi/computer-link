//! The user's limits on what agents may do on each computer, from
//! `agent-policy.json` in the data folder. Without that file, or an entry
//! for the computer, the tools do whatever they're asked.
//!
//! ```json
//! { "devices": {
//!     "room-pc": { "folders": ["~/work"], "confirm": ["delete", "restart"] },
//!     "*": { "confirm": ["delete"] } } }
//! ```
//!
//! This catches an agent's mistakes. It is no sandbox: a command that starts
//! in an allowed folder can still leave it.

use std::collections::HashMap;
use std::fs;
use std::net::IpAddr;

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;

use crate::{settings, tailnet};

const FILE: &str = "agent-policy.json";
/// The entry for computers without one of their own.
const REST: &str = "*";

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    devices: HashMap<String, Rules>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Rules {
    /// Where agents may work. Unset is anywhere.
    folders: Option<Vec<String>>,
    #[serde(default)]
    confirm: Vec<Action>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(super) enum Action {
    /// A sync that deletes files.
    Delete,
    Restart,
    Shutdown,
    Sleep,
}

impl Action {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Delete => "deleting files with a sync",
            Self::Restart => "a restart",
            Self::Shutdown => "a shutdown",
            Self::Sleep => "sleep",
        }
    }
}

/// What applies to one computer.
#[derive(Debug)]
pub(super) struct Policy {
    device: String,
    windows: bool,
    rules: Rules,
}

impl Policy {
    /// The policy for `device`, however it was named. An unreadable file, or
    /// a computer that can't be told apart, is an error rather than no policy.
    pub(super) async fn of(device: &str) -> Result<Option<Self>> {
        let path = settings::data_dir()?.join(FILE);
        let bytes = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => {
                return Err(e).with_context(|| format!("could not read {}", path.display()));
            }
        };
        let file: File = serde_json::from_slice(&bytes)
            .with_context(|| format!("the user must fix {}", path.display()))?;
        // Saved pairings cover computers reached without Tailscale.
        let mut nodes: Vec<tailnet::Node> = match tailnet::status().await {
            Ok(status) => status.hosts().cloned().collect(),
            Err(_) => Vec::new(),
        };
        nodes.extend(
            crate::lan::saved::saved_hosts()
                .iter()
                .map(|host| host.node()),
        );
        file.covering(device, &nodes)
    }

    /// Refuses work in `folder` if the user hasn't allowed it there.
    pub(super) fn folder(this: Option<&Self>, folder: &str) -> Result<()> {
        let Some((this, allowed)) = this.and_then(|p| Some((p, p.rules.folders.as_ref()?))) else {
            return Ok(());
        };
        let wanted = parts(folder, this.windows)?;
        for base in allowed {
            let base = parts(base, this.windows)
                .with_context(|| format!("the user must fix `{base}` in {FILE}"))?;
            if wanted.starts_with(&base) {
                return Ok(());
            }
        }
        bail!(
            "the user's policy doesn't let agents work in {folder} on {}. Allowed: {}",
            this.device,
            list(allowed)
        )
    }

    /// Like [`Self::folder`], for a tool whose caller may leave the folder out.
    pub(super) fn named_folder(
        this: Option<&Self>,
        folder: Option<&str>,
        name: &str,
    ) -> Result<()> {
        match folder {
            Some(folder) => Self::folder(this, folder),
            None => Self::anywhere(this, &format!("give `{name}`")),
        }
    }

    /// Refuses a tool that can't say where it works, if that is limited.
    pub(super) fn anywhere(this: Option<&Self>, instead: &str) -> Result<()> {
        match this.and_then(|p| Some((p, p.rules.folders.as_ref()?))) {
            None => Ok(()),
            Some((this, allowed)) => bail!(
                "the user's policy limits agents on {} to some folders, so {instead}. Allowed: {}",
                this.device,
                list(allowed)
            ),
        }
    }

    /// Refuses `action` until the caller says the user agreed, if the user
    /// wants to be asked.
    pub(super) fn confirm(this: Option<&Self>, action: Action, confirmed: bool) -> Result<()> {
        if let Some(this) = this
            && !confirmed
            && this.rules.confirm.contains(&action)
        {
            bail!(
                "the user's policy asks for confirmation before {} on {}. Ask the user, and only \
                 if they agree call again with `confirm`",
                action.name(),
                this.device
            );
        }
        Ok(())
    }

    /// [`Self::confirm`] for every power action `command` seems to ask for.
    pub(super) fn confirm_command(
        this: Option<&Self>,
        command: &str,
        confirmed: bool,
    ) -> Result<()> {
        for action in power_actions(command) {
            Self::confirm(this, action, confirmed)?;
        }
        Ok(())
    }
}

fn list(folders: &[String]) -> String {
    if folders.is_empty() {
        "none".into()
    } else {
        folders.join(", ")
    }
}

impl File {
    fn covering(mut self, device: &str, nodes: &[tailnet::Node]) -> Result<Option<Policy>> {
        let query = device.trim().trim_end_matches('.');
        let ip = query.parse::<IpAddr>().ok();
        let mut matching = nodes.iter().filter(|node| match ip {
            Some(ip) => node.tailscale_ips.contains(&ip),
            None => node.matches_name(query),
        });
        let node = matching.next().with_context(|| {
            format!("no computer of yours matches `{device}`, so {FILE} can't be applied")
        })?;
        let name = node.short_name().to_owned();
        // A saved pairing can list the same computer again.
        ensure!(
            matching.all(|other| other.short_name().eq_ignore_ascii_case(&name)),
            "more than one computer matches `{device}`, so {FILE} can't be applied"
        );
        let mut own = self
            .devices
            .keys()
            .filter(|key| node.matches_name(key))
            .cloned();
        let key = own.next();
        ensure!(
            own.next().is_none(),
            "{FILE} has more than one entry for {name}"
        );
        Ok(self
            .devices
            .remove(key.as_deref().unwrap_or(REST))
            .map(|rules| Policy {
                device: name,
                windows: node.os.eq_ignore_ascii_case("windows"),
                rules,
            }))
    }
}

/// A folder's names from its root down. Relative paths start at the home
/// folder, as they do for every tool.
fn parts(path: &str, windows: bool) -> Result<Vec<String>> {
    let mut path = path.trim().to_owned();
    if windows {
        path = path.replace('\\', "/").to_lowercase();
    }
    let drive = windows
        && path.as_bytes().get(1) == Some(&b':')
        && path.as_bytes()[0].is_ascii_alphabetic();
    let (root, rest) = if path == "~" || path.starts_with("~/") {
        ("~", &path[1..])
    } else if let Some(rest) = path.strip_prefix("//") {
        ("//", rest)
    } else if let Some(rest) = path.strip_prefix('/') {
        ("/", rest)
    } else if drive {
        ensure!(
            path.len() == 2 || path.as_bytes()[2] == b'/',
            "`{path}` is not a whole path"
        );
        (&path[..2], &path[2..])
    } else {
        ("~", path.as_str())
    };
    let mut parts = vec![root.to_owned()];
    for name in rest.split('/').filter(|name| !matches!(*name, "" | ".")) {
        // Windows ignores these at the end of a name.
        let name = if windows {
            name.trim_end_matches(['.', ' '])
        } else {
            name
        };
        ensure!(
            !matches!(name, "" | ".."),
            "`{path}` must not go up with `..`"
        );
        parts.push(name.to_owned());
    }
    Ok(parts)
}

/// The power actions a command looks like it asks for. It errs towards
/// seeing one, because the cost is a question, but it can be fooled.
fn power_actions(command: &str) -> Vec<Action> {
    let command = command.to_ascii_lowercase();
    let words: Vec<&str> = command
        .split(|c: char| c.is_whitespace() || ";&|()'\"`{}$,".contains(c))
        .map(|word| {
            let name = word.rsplit(['/', '\\']).next().unwrap_or(word);
            // `/r` is an option, and not a path to one.
            let name = if word.starts_with('/') && word.rfind('/') == Some(0) {
                word
            } else {
                name
            };
            name.strip_suffix(".exe").unwrap_or(name)
        })
        .filter(|word| !word.is_empty())
        .collect();
    let has = |word: &str| words.contains(&word);
    // Other commands' options mean other things.
    let options: &[&str] = words
        .iter()
        .position(|word| *word == "shutdown")
        .map_or(&[], |at| &words[at + 1..words.len().min(at + 6)]);
    let option = |list: &[&str]| options.iter().any(|word| list.contains(word));
    let any = |list: &[&str]| list.iter().any(|word| has(word));
    let mut actions = Vec::new();
    let mut add = |action: Action, when: bool| {
        if when && !actions.contains(&action) {
            actions.push(action);
        }
    };
    let ours = any(&["cl", "computer-link"]) && has("power");
    let init = any(&["init", "telinit"]);
    // macOS: `tell application "System Events" to shut down`.
    let script = has("osascript");
    let off = has("shutdown") && !ours;
    let restarts = option(&["/r", "-r", "/g", "-g", "--reboot"]);
    let hibernates = option(&["/h"]);
    let cancels = option(&["/a", "-a", "-c"]);
    add(
        Action::Restart,
        any(&["reboot", "restart-computer"])
            || off && restarts
            || (ours || script) && has("restart")
            || init && has("6"),
    );
    add(
        Action::Shutdown,
        any(&["poweroff", "stop-computer", "halt"])
            || off && !restarts && !hibernates && !cancels
            || ours && has("shutdown")
            || script && has("shut")
            || init && has("0"),
    );
    add(
        Action::Sleep,
        any(&["sleepnow", "windows-suspend", "setsuspendstate"])
            || command.contains("powrprof")
            || has("systemctl") && any(&["suspend", "hibernate", "hybrid-sleep", "sleep"])
            || off && hibernates
            || (ours || script) && has("sleep"),
    );
    actions
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn nodes() -> Vec<tailnet::Node> {
        let node = |name: &str, os: &str, ip: &str| tailnet::Node {
            host_name: name.to_uppercase(),
            dns_name: format!("{name}.x.ts.net."),
            os: os.into(),
            tailscale_ips: vec![ip.parse().unwrap()],
            ..Default::default()
        };
        vec![
            node("room-pc", "windows", "100.64.0.2"),
            node("desk", "linux", "100.64.0.3"),
        ]
    }

    fn policy(rules: serde_json::Value, device: &str) -> Result<Option<Policy>> {
        let file: File = serde_json::from_value(json!({ "devices": rules })).unwrap();
        file.covering(device, &nodes())
    }

    #[test]
    fn a_computer_gets_its_policy_by_any_of_its_names() {
        let rules = json!({ "Room-PC": { "confirm": ["restart"] }, "*": {} });
        for name in ["room-pc", "ROOM-PC", "room-pc.x.ts.net.", "100.64.0.2"] {
            let policy = policy(rules.clone(), name).unwrap().unwrap();
            assert_eq!(policy.rules.confirm, [Action::Restart], "{name}");
            assert!(policy.windows);
        }
        let rest = policy(rules.clone(), "desk").unwrap().unwrap();
        assert!(rest.rules.confirm.is_empty());
        // Unknown computers are refused, not let through.
        assert!(policy(rules, "192.168.1.5").is_err());
        assert!(policy(json!({ "room-pc": {} }), "desk").unwrap().is_none());
        assert!(policy(json!({ "room-pc": {}, "ROOM-PC": {} }), "room-pc").is_err());
    }

    #[test]
    fn misspelled_policies_are_errors() {
        for bad in [
            json!({ "devices": { "a": { "folder": ["~"] } } }),
            json!({ "devices": { "a": { "confirm": ["reboot"] } } }),
            json!({ "device": {} }),
        ] {
            assert!(
                serde_json::from_value::<File>(bad.clone()).is_err(),
                "{bad}"
            );
        }
    }

    #[test]
    fn work_stays_in_the_allowed_folders() {
        let on = |device: &str, folders: &[&str], wanted: &str| {
            let rules = json!({ "*": { "folders": folders } });
            let policy = policy(rules, device).unwrap();
            Policy::folder(policy.as_ref(), wanted).is_ok()
        };
        let linux = ["~/work", "/srv/data"];
        for good in ["~/work", "work/a", "~/work/a/", "/srv/data/x", "./work"] {
            assert!(on("desk", &linux, good), "{good}");
        }
        for bad in [
            "~",
            "",
            "~/workshop",
            "~/Work",
            "~/work/../x",
            "/srv",
            "/home/me/work",
            "~me/work",
        ] {
            assert!(!on("desk", &linux, bad), "{bad}");
        }
        let windows = [r"D:\Builds", "~/Work"];
        for good in ["d:/builds/x", r"D:\BUILDS", r"~\work\a", "work."] {
            assert!(on("room-pc", &windows, good), "{good}");
        }
        for bad in [
            r"D:\",
            r"D:builds",
            r"C:\Builds",
            r"D:\Builds\..\x",
            r"D:\Builds\.. \x",
            r"\\pc\d$\builds",
            r"\Builds",
        ] {
            assert!(!on("room-pc", &windows, bad), "{bad}");
        }
        assert!(!on("desk", &[], "~/work"), "an empty list allows nowhere");
    }

    #[test]
    fn without_a_folder_list_everywhere_is_allowed() {
        for policy in [
            None,
            policy(json!({ "*": { "confirm": ["delete"] } }), "desk").unwrap(),
        ] {
            assert!(Policy::folder(policy.as_ref(), "/etc").is_ok());
            assert!(Policy::named_folder(policy.as_ref(), None, "to").is_ok());
        }
        let limited = policy(json!({ "*": { "folders": ["~"] } }), "desk").unwrap();
        assert!(Policy::named_folder(limited.as_ref(), None, "to").is_err());
    }

    #[test]
    fn only_listed_actions_need_confirming() {
        let policy = policy(json!({ "*": { "confirm": ["delete", "restart"] } }), "desk").unwrap();
        let policy = policy.as_ref();
        assert!(Policy::confirm(policy, Action::Delete, false).is_err());
        assert!(Policy::confirm(policy, Action::Delete, true).is_ok());
        assert!(Policy::confirm(policy, Action::Sleep, false).is_ok());
        assert!(Policy::confirm(None, Action::Delete, false).is_ok());
        assert!(Policy::confirm_command(policy, "sudo reboot", false).is_err());
        assert!(Policy::confirm_command(policy, "sudo poweroff", false).is_ok());
    }

    #[test]
    fn power_commands_are_recognised() {
        use Action::*;
        for (command, expected) in [
            ("sudo reboot", vec![Restart]),
            ("systemctl --no-ask-password reboot", vec![Restart]),
            ("make && /sbin/poweroff", vec![Shutdown]),
            ("shutdown /r /t 0", vec![Restart]),
            (r"C:\Windows\System32\shutdown.exe -s -t 0", vec![Shutdown]),
            ("shutdown -h now", vec![Shutdown]),
            ("shutdown /h", vec![Sleep]),
            ("shutdown /a", vec![]),
            ("rm -r x && shutdown now", vec![Shutdown]),
            ("powershell -c \"Restart-Computer -Force\"", vec![Restart]),
            ("systemctl suspend", vec![Sleep]),
            ("pmset sleepnow", vec![Sleep]),
            (
                "rundll32.exe powrprof.dll,SetSuspendState 0,1,0",
                vec![Sleep],
            ),
            (
                "osascript -e 'tell application \"System Events\" to shut down'",
                vec![Shutdown],
            ),
            ("cl power restart desk", vec![Restart]),
            ("cl power sleep desk", vec![Sleep]),
            ("sleep 30; make", vec![]),
            ("systemctl restart nginx", vec![]),
            ("cargo build --release", vec![]),
        ] {
            assert_eq!(power_actions(command), expected, "{command}");
        }
    }
}
