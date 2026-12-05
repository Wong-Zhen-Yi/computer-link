//! A shared diagnostic log of every Tailscale CLI call Computer Link makes.
//!
//! On macOS the `tailscale` command is the Tailscale app itself, and every
//! call asks macOS to start the Tailscale VPN, even one the user turned off.
//! Every Computer Link process (launcher, host, `cl mcp`, `cl connect`)
//! appends one JSON line per call to `tailscale-cli.jsonl` in the data
//! directory. Reading that one file shows calls that overlap across
//! processes, how often each process calls, slow or failed calls, and when
//! Tailscale's state changed. Each process also warns in its own log about
//! slow calls, failures and bursts.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::Result;
use serde::Deserialize;

const FILE: &str = "tailscale-cli.jsonl";
/// Past this size the log moves to `tailscale-cli.1.jsonl` and starts over.
const MAX_BYTES: u64 = 1024 * 1024;
/// A call that takes longer than this is logged as a warning.
const SLOW: Duration = Duration::from_secs(2);
/// More calls than this in a minute from one process is logged as a warning.
const BUSY_PER_MINUTE: u32 = 20;
const WINDOW: Duration = Duration::from_secs(60);

/// Calls made by this process in the current minute.
struct Window {
    start: Instant,
    calls: u32,
    failures: u32,
    slowest: Duration,
}

struct State {
    window: Option<Window>,
    /// The last `BackendState` a status call returned.
    backend: Option<String>,
    /// The previous call failed, so the next failure is logged quietly.
    failing: bool,
}

static STATE: Mutex<State> = Mutex::new(State {
    window: None,
    backend: None,
    failing: false,
});

/// One Tailscale CLI call: created before waiting for the CLI lock (macOS).
pub struct Call {
    args: String,
    queued: Instant,
}

/// A call that is about to run, holding the CLI lock on macOS.
pub struct Running {
    args: String,
    waited: Duration,
    started: Instant,
}

impl Call {
    pub fn begin(args: &[&str]) -> Self {
        Self {
            args: args.join(" "),
            queued: Instant::now(),
        }
    }

    pub fn started(self) -> Running {
        Running {
            args: self.args,
            waited: self.queued.elapsed(),
            started: Instant::now(),
        }
    }
}

impl Running {
    /// Notes the call and appends its line to the shared log. The file write
    /// runs on Tokio's blocking pool, so a slow disk doesn't hold up an async
    /// worker.
    pub async fn finish(self, result: &Result<Vec<u8>>) {
        let took = self.started.elapsed();
        let backend = match result {
            Ok(stdout) if self.args.starts_with("status") => backend_state(stdout),
            _ => None,
        };
        let error = result.as_ref().err().map(|e| one_line(&format!("{e:#}")));
        let previous = note(&self.args, took, error.as_deref(), backend.as_deref());
        let record = Record {
            args: &self.args,
            waited: self.waited,
            took,
            error: error.as_deref(),
            backend: backend.as_deref(),
            previous: previous.as_deref(),
        };
        let line = record.line();
        let written = tokio::task::spawn_blocking(move || append(&line))
            .await
            .unwrap_or_else(|e| Err(e.into()));
        if let Err(e) = written {
            log::debug!("could not write the Tailscale CLI log: {e:#}");
        }
    }
}

/// Updates this process's counters and writes its own log lines. Returns the
/// Tailscale state seen before this call, when this call saw it change.
fn note(args: &str, took: Duration, error: Option<&str>, backend: Option<&str>) -> Option<String> {
    let mut state = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let now = Instant::now();
    let window = state.window.get_or_insert(Window {
        start: now,
        calls: 0,
        failures: 0,
        slowest: Duration::ZERO,
    });
    if now.duration_since(window.start) >= WINDOW {
        if window.calls > BUSY_PER_MINUTE {
            log::warn!(
                "{} Tailscale CLI calls in the last minute ({} failed, slowest {} ms)",
                window.calls,
                window.failures,
                window.slowest.as_millis()
            );
        }
        *window = Window {
            start: now,
            calls: 0,
            failures: 0,
            slowest: Duration::ZERO,
        };
    }
    window.calls += 1;
    window.slowest = window.slowest.max(took);
    if error.is_some() {
        window.failures += 1;
    }

    match error {
        Some(e) if !state.failing => {
            log::warn!("tailscale {args} failed after {} ms: {e}", took.as_millis())
        }
        Some(e) => log::debug!(
            "tailscale {args} failed again after {} ms: {e}",
            took.as_millis()
        ),
        None if took >= SLOW => log::warn!("tailscale {args} took {} ms", took.as_millis()),
        None => log::debug!("tailscale {args} took {} ms", took.as_millis()),
    }
    state.failing = error.is_some();

    let backend = backend?;
    if state.backend.as_deref() == Some(backend) {
        return None;
    }
    let previous = state.backend.replace(backend.to_owned());
    match &previous {
        Some(before) => log::info!("Tailscale state changed from {before} to {backend}"),
        None => log::debug!("Tailscale state is {backend}"),
    }
    if cfg!(target_os = "macos") && backend != "Running" {
        log::info!(
            "Tailscale is {backend}. Each Tailscale CLI call on macOS asks macOS to start the Tailscale VPN"
        );
    }
    previous
}

struct Record<'a> {
    args: &'a str,
    waited: Duration,
    took: Duration,
    error: Option<&'a str>,
    backend: Option<&'a str>,
    previous: Option<&'a str>,
}

impl Record<'_> {
    fn line(&self) -> Vec<u8> {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default();
        let mut record = serde_json::json!({
            "utc": utc(now),
            "t_ms": now.as_millis() as u64,
            "pid": std::process::id(),
            "role": role(),
            "args": self.args,
            "waited_ms": self.waited.as_millis() as u64,
            "ms": self.took.as_millis() as u64,
            "ok": self.error.is_none(),
        });
        if let Some(error) = self.error {
            record["error"] = error.into();
        }
        if let Some(backend) = self.backend {
            record["state"] = backend.into();
        }
        if let Some(previous) = self.previous {
            record["state_was"] = previous.into();
        }
        let mut line = serde_json::to_vec(&record).unwrap_or_default();
        line.push(b'\n');
        line
    }
}

pub fn path() -> Result<PathBuf> {
    Ok(crate::settings::data_dir()?.join(FILE))
}

/// Appends one line. Each line is a single append, so lines from different
/// processes don't interleave. Two processes rotating at once can lose a
/// few lines, which is fine for a diagnostic log.
fn append(line: &[u8]) -> Result<()> {
    let path = path()?;
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    if fs::metadata(&path).is_ok_and(|m| m.len() + line.len() as u64 > MAX_BYTES) {
        let _ = fs::rename(&path, path.with_extension("1.jsonl"));
    }
    OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)?
        .write_all(line)?;
    Ok(())
}

/// The Computer Link command this process runs, such as `host` or `mcp`.
fn role() -> &'static str {
    static ROLE: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    ROLE.get_or_init(|| {
        std::env::args()
            .skip(1)
            .find(|a| !a.starts_with('-'))
            .unwrap_or_else(|| "cl".into())
    })
}

fn backend_state(stdout: &[u8]) -> Option<String> {
    #[derive(Deserialize)]
    struct Status {
        #[serde(rename = "BackendState", default)]
        backend_state: String,
    }
    serde_json::from_slice::<Status>(stdout)
        .ok()
        .map(|s| s.backend_state)
        .filter(|s| !s.is_empty())
}

fn one_line(text: &str) -> String {
    let mut line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.len() > 300 {
        let mut end = 300;
        while !line.is_char_boundary(end) {
            end -= 1;
        }
        line.truncate(end);
        line.push('…');
    }
    line
}

fn utc(since_epoch: Duration) -> String {
    let at = time::OffsetDateTime::UNIX_EPOCH + since_epoch;
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}.{:03}Z",
        at.year(),
        u8::from(at.month()),
        at.day(),
        at.hour(),
        at.minute(),
        at.second(),
        at.millisecond()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_backend_state_from_status() {
        let status = br#"{"Version":"1.80","BackendState":"Stopped","Self":{"HostName":"mac"}}"#;
        assert_eq!(backend_state(status).as_deref(), Some("Stopped"));
        assert_eq!(backend_state(b"not json"), None);
        assert_eq!(backend_state(br#"{"BackendState":""}"#), None);
    }

    #[test]
    fn formats_utc_times() {
        assert_eq!(
            utc(Duration::from_millis(1_796_386_800_290)),
            "2026-12-04T12:20:00.290Z"
        );
    }

    #[test]
    fn records_are_single_json_lines() {
        let record = Record {
            args: "status --json",
            waited: Duration::from_millis(12),
            took: Duration::from_millis(340),
            error: Some(&one_line("tailscale status:\n  IPC is already established")),
            backend: None,
            previous: None,
        };
        let line = record.line();
        assert_eq!(line.iter().filter(|&&b| b == b'\n').count(), 1);
        let value: serde_json::Value = serde_json::from_slice(&line).unwrap();
        assert_eq!(value["args"], "status --json");
        assert_eq!(value["waited_ms"], 12);
        assert_eq!(value["ms"], 340);
        assert_eq!(value["ok"], false);
        assert_eq!(
            value["error"],
            "tailscale status: IPC is already established"
        );
        assert!(value.get("state").is_none());
    }

    #[test]
    fn notes_state_changes_once() {
        assert_eq!(
            note("status --json", Duration::ZERO, None, Some("Running")),
            None
        );
        assert_eq!(
            note("status --json", Duration::ZERO, None, Some("Running")),
            None
        );
        assert_eq!(
            note("status --json", Duration::ZERO, None, Some("Stopped")).as_deref(),
            Some("Running")
        );
    }
}
