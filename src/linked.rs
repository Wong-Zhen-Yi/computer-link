//! Linked apps: programs this computer runs for the user's other computers.
//!
//! Another app on a viewer (such as Whisper flow) sends a payload with
//! `cl linked run`; the host looks the app up in its registry, runs the
//! registered command with the payload on stdin and sends back the exit code
//! and output (`Request::Linked`). The same registry records which local apps
//! may type into a focused viewer with `cl type` (`typing`).

use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncWriteExt;

use crate::proto::LinkedOutcome;
use crate::settings::{atomic_write, data_dir};

/// The registry's file name in Computer Link's data folder.
pub const FILE: &str = "linked-apps.json";
/// The largest payload a host accepts for one run.
pub const MAX_PAYLOAD: usize = 256 * 1024 * 1024;
/// How long a host lets a linked app run.
pub const RUN_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// How much of each output stream a host sends back. Both together, with the
/// message around them, stay under `proto::MAX_FRAME`.
const MAX_OUTPUT: usize = 7 * 1024 * 1024;

/// The apps this computer hosts and the local apps that may type into a
/// focused viewer.
#[derive(Debug, Default, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Registry {
    pub apps: BTreeMap<String, App>,
    /// Local apps that asked to type into a focused viewer, and whether they may.
    pub senders: BTreeMap<String, bool>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct App {
    /// The program and its arguments.
    pub command: Vec<String>,
    #[serde(default = "enabled")]
    pub enabled: bool,
}

fn enabled() -> bool {
    true
}

impl Registry {
    /// Where this account's registry lives.
    pub fn path() -> Result<PathBuf> {
        Ok(data_dir()?.join(FILE))
    }

    /// Reads the registry, or an empty one when there is none.
    pub fn load_from(path: &Path) -> Result<Self> {
        match fs::read(path) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .with_context(|| format!("{} is not a valid linked-apps file", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("could not read {}", path.display())),
        }
    }

    /// Reads this account's registry. An unreadable one counts as empty.
    pub fn load() -> Self {
        Self::path()
            .and_then(|p| Self::load_from(&p))
            .inspect_err(|e| log::warn!("{e:#}"))
            .unwrap_or_default()
    }

    pub fn save_to(&self, path: &Path) -> Result<()> {
        atomic_write(path, |file| {
            serde_json::to_writer_pretty(file, self)?;
            Ok(())
        })
    }

    /// Changes the registry at `path` under a lock, so two programs changing
    /// it at once don't lose each other's change. Returns `change`'s result.
    pub fn update<T>(path: &Path, change: impl FnOnce(&mut Self) -> T) -> Result<T> {
        let dir = path.parent().context("missing parent directory")?;
        fs::create_dir_all(dir)?;
        let lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join("linked-apps.lock"))?;
        lock.lock()?;
        let mut registry = Self::load_from(path)?;
        let before = registry.clone();
        let result = change(&mut registry);
        if registry != before {
            registry.save_to(path)?;
        }
        Ok(result)
    }

    /// The names of the apps this computer runs for others, sorted.
    pub fn enabled_apps(&self) -> Vec<String> {
        self.apps
            .iter()
            .filter(|(_, app)| app.enabled && !app.command.is_empty())
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// The command registered for `app`, when it is registered and enabled.
    pub fn command(&self, app: &str) -> Result<&[String]> {
        match self.apps.get(app) {
            None => bail!("this computer has no linked app named `{app}`"),
            Some(a) if !a.enabled => bail!("the linked app `{app}` is turned off on this computer"),
            Some(a) if a.command.is_empty() => bail!("the linked app `{app}` has no command"),
            Some(a) => Ok(&a.command),
        }
    }

    /// Whether `sender` may type into a focused viewer. A sender seen for the
    /// first time is recorded as allowed.
    pub fn allow_sender(&mut self, sender: &str) -> bool {
        *self.senders.entry(sender.to_string()).or_insert(true)
    }
}

/// Runs `app` from `registry` with `payload` on its stdin.
pub async fn run(registry: &Registry, app: &str, payload: Vec<u8>) -> Result<LinkedOutcome> {
    let command = registry.command(app)?.to_vec();
    execute(&command, payload, RUN_TIMEOUT).await
}

/// Runs `command` with `payload` on its stdin, and collects its exit code and
/// output. Fails when it can't start or runs longer than `timeout`.
pub async fn execute(
    command: &[String],
    payload: Vec<u8>,
    timeout: Duration,
) -> Result<LinkedOutcome> {
    let (program, args) = command.split_first().context("empty command")?;
    let mut cmd = tokio::process::Command::new(program);
    cmd.args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(crate::CREATE_NO_WINDOW);
    let mut child = cmd
        .spawn()
        .with_context(|| format!("could not start {program}"))?;
    let mut stdin = child.stdin.take().context("no stdin")?;
    let feed = async move {
        // A program that exits without reading all of its input is fine.
        let _ = stdin.write_all(&payload).await;
        drop(stdin);
    };

    let (_, output) = tokio::time::timeout(timeout, async {
        tokio::join!(feed, child.wait_with_output())
    })
    .await
    .with_context(|| format!("{program} ran longer than {} s", timeout.as_secs()))?;
    let output = output?;
    Ok(LinkedOutcome {
        // A program killed by a signal has no exit code.
        code: output.status.code().unwrap_or(-1),
        stdout: truncate(output.stdout),
        stderr: truncate(output.stderr),
    })
}

fn truncate(mut bytes: Vec<u8>) -> Vec<u8> {
    bytes.truncate(MAX_OUTPUT);
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A command that prints the input lines containing `x`, and exits 1
    /// when there are none.
    fn grep_x() -> Vec<String> {
        if cfg!(windows) {
            vec!["findstr".into(), "x".into()]
        } else {
            vec!["grep".into(), "x".into()]
        }
    }

    fn registry_with(enabled: bool) -> Registry {
        let mut registry = Registry::default();
        registry.apps.insert(
            "grep".into(),
            App {
                command: grep_x(),
                enabled,
            },
        );
        registry
    }

    #[test]
    fn registry_round_trips_through_its_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        assert_eq!(Registry::load_from(&path).unwrap(), Registry::default());

        let mut registry = registry_with(true);
        registry.senders.insert("Whisper flow".into(), true);
        registry.save_to(&path).unwrap();
        assert_eq!(Registry::load_from(&path).unwrap(), registry);

        // The documented shape, with `enabled` left out, reads as enabled.
        fs::write(
            &path,
            r#"{"apps":{"whisper-flow":{"command":["/abs/prog","arg"]}},"senders":{"Whisper flow":false}}"#,
        )
        .unwrap();
        let read = Registry::load_from(&path).unwrap();
        assert_eq!(read.enabled_apps(), ["whisper-flow"]);
        assert_eq!(read.apps["whisper-flow"].command, ["/abs/prog", "arg"]);
        assert_eq!(read.senders["Whisper flow"], false);
    }

    #[test]
    fn update_records_new_senders_as_allowed_and_keeps_refusals() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE);
        assert!(Registry::update(&path, |r| r.allow_sender("Whisper flow")).unwrap());
        Registry::update(&path, |r| r.senders.insert("Whisper flow".into(), false)).unwrap();
        assert!(!Registry::update(&path, |r| r.allow_sender("Whisper flow")).unwrap());
        assert_eq!(
            Registry::load_from(&path).unwrap().senders["Whisper flow"],
            false
        );
    }

    #[tokio::test]
    async fn run_feeds_the_payload_and_returns_the_output() {
        let outcome = run(&registry_with(true), "grep", b"axe\nbee\n".to_vec())
            .await
            .unwrap();
        assert_eq!(outcome.code, 0);
        let stdout = String::from_utf8_lossy(&outcome.stdout);
        assert!(
            stdout.contains("axe") && !stdout.contains("bee"),
            "{stdout:?}"
        );
    }

    #[tokio::test]
    async fn run_passes_a_failing_exit_code_through() {
        let outcome = run(&registry_with(true), "grep", b"bee\n".to_vec())
            .await
            .unwrap();
        assert_eq!(outcome.code, 1);
        assert!(outcome.stdout.is_empty());
    }

    #[tokio::test]
    async fn run_refuses_unknown_and_disabled_apps() {
        let unknown = run(&registry_with(true), "other", Vec::new()).await;
        assert!(unknown.unwrap_err().to_string().contains("no linked app"));
        let disabled = run(&registry_with(false), "grep", Vec::new()).await;
        assert!(disabled.unwrap_err().to_string().contains("turned off"));
        assert!(registry_with(false).enabled_apps().is_empty());
    }
}
