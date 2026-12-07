//! Launcher and device browser. Each outgoing session runs in its own process.

use std::collections::{HashMap, VecDeque};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use eframe::egui;

mod backups;
mod dialogs;
mod files;
#[cfg(any(target_os = "linux", windows))]
mod internet_sharing;
mod phone;
mod power;
mod screen;
mod setup;
mod tailscale;
mod terminal;
mod theme;
mod transfers;
mod updates;
mod view;
mod widgets;

use crate::hosting;
use crate::lan::{Route, saved};
use crate::profile::Profile;
use crate::settings::{APP_ID, Settings};
use crate::tailnet::{self, Node};
use crate::{client, launcher, media, net, proto, traffic};

#[cfg(target_os = "linux")]
pub use setup::askpass;

const REFRESH_EVERY: Duration = Duration::from_secs(15);
const LOG_LINES: usize = 500;
const LOCAL_NETWORK_LABEL: &str = "Local network";

pub struct Launch {
    pub address: String,
    pub port: u16,
    pub view_only: bool,
}

#[cfg(target_os = "linux")]
pub fn display_configured() -> bool {
    ["DISPLAY", "WAYLAND_DISPLAY", "WAYLAND_SOCKET"]
        .iter()
        .any(|name| std::env::var_os(name).is_some_and(|value| !value.is_empty()))
}

pub fn check_display() -> Result<()> {
    #[cfg(target_os = "linux")]
    anyhow::ensure!(
        display_configured(),
        "the Computer Link window needs a graphical session. Run it from your desktop, or use `cl --help` for terminal commands"
    );
    Ok(())
}

/// Opens a window for one session. It does not count as the launcher.
pub fn run(launch: Launch) -> Result<()> {
    check_display()?;
    open_window(Some(launch), None)
}

/// Opens the launcher. The caller holds the launcher lock.
pub fn open_launcher(signals: launcher::Signals) -> Result<()> {
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    std::thread::spawn(|| {
        let exe = {
            #[cfg(target_os = "linux")]
            {
                hosting::binary_path()
                    .ok()
                    .filter(|p| p.is_file())
                    .or_else(|| std::env::current_exe().ok())
            }
            #[cfg(not(target_os = "linux"))]
            {
                std::env::current_exe().ok()
            }
        };
        if let Some(exe) = exe
            && let Err(e) = crate::phone::start(&exe)
        {
            log::debug!("could not start background power service: {e:#}");
        }
    });
    open_window(None, Some(signals))
}

fn open_window(launch: Option<Launch>, signals: Option<launcher::Signals>) -> Result<()> {
    // A launcher an update restarted opens without taking focus, perhaps
    // from a game, and stays minimized if the old one was.
    let quiet = signals
        .as_ref()
        .and_then(|_| std::env::var(crate::update::QUIET_START_ENV).ok());
    let minimized = quiet.as_deref() == Some("minimized");
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Computer Link")
            .with_app_id(APP_ID)
            .with_inner_size([1380.0, 850.0])
            .with_min_inner_size([560.0, 420.0])
            .with_active(quiet.is_none()),
        persist_window: launch.is_none(),
        ..Default::default()
    };
    eframe::run_native(
        "Computer Link",
        options,
        Box::new(move |cc| {
            let mut app = Gui::new(cc)?;
            if minimized {
                cc.egui_ctx
                    .send_viewport_cmd(egui::ViewportCommand::Minimized(true));
            }
            app.launcher = signals;
            if let Some(launch) = launch {
                app.launch(&cc.egui_ctx, launch);
            }
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| anyhow::anyhow!("could not open the window: {e}"))
}

type Log = Arc<Mutex<VecDeque<String>>>;

fn push_log(log: &Log, line: String) {
    let mut l = log.lock().unwrap();
    if l.len() == LOG_LINES {
        l.pop_front();
    }
    l.push_back(line);
}

#[derive(Clone, PartialEq)]
enum AppState {
    Checking,
    Ready,
    Busy,
    NotHosting,
    Refused(String),
    Offline,
}

#[derive(Clone)]
struct Device {
    node: Node,
    app: AppState,
    /// The interface used by a saved LAN pairing when Tailscale couldn't reach it.
    lan: Option<&'static str>,
    /// The git commit its host reported, `None` before it answers or from
    /// hosts that don't report one.
    commit: Option<String>,
    can_update: bool,
}

impl Device {
    fn state(&self, remote_port: u16, probe_port: Option<u16>) -> &AppState {
        if self.node.online && probe_port != Some(remote_port) {
            &AppState::Checking
        } else {
            &self.app
        }
    }
}

#[derive(Default)]
struct Tailnet {
    me: Option<Node>,
    error: Option<String>,
    shields_up: bool,
    /// Shared with each frame's snapshot, so drawing doesn't copy the list.
    /// Changes go through `Arc::make_mut`.
    devices: Arc<Vec<Device>>,
    port: Option<u16>,
    refreshing: bool,
    pending_refresh: bool,
}

/// A child `computer-link` process and the last thing it said.
struct Proc {
    child: Option<Child>,
    /// Takes commands such as `mute`, one per line (see `client::read_commands`).
    stdin: Option<ChildStdin>,
    status: Arc<Mutex<Status>>,
    exited: Option<String>,
    /// Set when the user stopped this process from the launcher.
    stopped: bool,
}

#[derive(Clone, Default, PartialEq)]
struct Status {
    /// The most relevant recent line, already interpreted for display.
    text: String,
    /// The latest stats line from a session.
    stats: String,
    /// `LAN` or `Tailscale`, once connected.
    route: String,
    /// The streamed desktop size, once connected.
    size: String,
    /// Whether Tailscale said it is relaying this session.
    relayed: bool,
    /// Whether the session plays the host's sound, and whether it is muted.
    audio: bool,
    muted: bool,
    /// The latest file transfer line.
    files: String,
    /// Structured transfer progress for `File transfer` and `Sync` sessions.
    transfer: Option<TransferStatus>,
    /// Live transfers reported by a foreground host (macOS).
    host_transfers: Vec<crate::transfer::ActiveTransfer>,
    error: Option<String>,
}

#[derive(Clone, Default, PartialEq)]
pub(super) struct TransferStatus {
    /// True when pulling files from the remote computer to this computer.
    pub(super) pull: bool,
    /// Remote computer name.
    pub(super) remote: String,
    /// Destination folder on the receiving computer.
    pub(super) destination: String,
    /// File or folder currently being transferred.
    pub(super) file: String,
    /// Ordered item names in this transfer batch (for per-item status in the two-pane browser).
    pub(super) items: Vec<String>,
    /// Item names that finished transferring in this batch.
    pub(super) completed_items: Vec<String>,
    /// Item names that were skipped because the destination already matched.
    pub(super) skipped_items: Vec<String>,
    /// 1-based index of the current item when transferring multiple items.
    pub(super) item_index: Option<usize>,
    /// Total items in this transfer when known.
    pub(super) item_total: Option<usize>,
    /// 0..=100 progress for the current file.
    pub(super) percent: Option<u8>,
    /// Human-readable transferred/total and speed (e.g. "420 MB of 1.0 GB · 50 MB/s").
    pub(super) progress: String,
    /// Remaining time text (e.g. "about 12 s left").
    pub(super) eta: String,
    pub(super) source: String,
    pub(super) folder_activity: Option<crate::transfer::FolderActivity>,
}

impl TransferStatus {
    fn active_path(&self) -> Option<String> {
        if self.source.is_empty() {
            return None;
        }
        if let Some(relative) = self
            .folder_activity
            .as_ref()
            .and_then(|activity| activity.file.as_deref())
        {
            return Some(
                relative
                    .split('/')
                    .fold(self.source.clone(), |path, component| {
                        files::join_remote(&path, component)
                    }),
            );
        }
        Some(self.source.clone())
    }
}

impl Proc {
    fn spawn(
        args: &[String],
        label: String,
        debug_logs: bool,
        log: Log,
        ctx: egui::Context,
        interpret: fn(&mut Status, &str),
        initial_status: Status,
    ) -> Result<Self> {
        let exe = std::env::current_exe().context("cannot find the Computer Link program")?;
        let mut command = Command::new(exe);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(crate::CREATE_NO_WINDOW);
        }
        if debug_logs {
            command.env("RUST_LOG", "computer_link=debug");
        }
        if initial_status.transfer.is_some() {
            command.env("COMPUTER_LINK_TRANSFER_UI", "1");
        }
        let mut child = command
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("could not start Computer Link")?;
        let stdin = child.stdin.take();
        let status = Arc::new(Mutex::new(initial_status));
        let out: Box<dyn Read + Send> = Box::new(child.stdout.take().unwrap());
        let err: Box<dyn Read + Send> = Box::new(child.stderr.take().unwrap());
        for stream in [out, err] {
            let (status, log, ctx, label) =
                (status.clone(), log.clone(), ctx.clone(), label.clone());
            std::thread::spawn(move || {
                for line in BufReader::new(stream).lines().map_while(Result::ok) {
                    let (level, msg) = split_log_line(&line);
                    if !msg.starts_with("folder activity ") && !msg.starts_with("transfer source ")
                    {
                        push_log(&log, format!("{label}: {msg}"));
                    }
                    let changed = apply_line(&mut status.lock().unwrap(), level, msg, interpret);
                    // A chatty child (debug logs) would otherwise repaint the
                    // whole window for every line. Only a status change
                    // shows at once; new log lines wait for one repaint.
                    if changed {
                        ctx.request_repaint();
                    } else {
                        ctx.request_repaint_after(Duration::from_millis(100));
                    }
                }
            });
        }
        Ok(Self {
            child: Some(child),
            stdin,
            status,
            exited: None,
            stopped: false,
        })
    }

    /// Sends the child one line on stdin.
    fn command(&mut self, line: &str) {
        if let Some(stdin) = &mut self.stdin
            && writeln!(stdin, "{line}")
                .and_then(|_| stdin.flush())
                .is_err()
        {
            self.stdin = None;
        }
    }

    fn show_window(&mut self, launcher_xid: Option<u32>) {
        #[cfg(windows)]
        if let Some(child) = &self.child {
            use windows_sys::Win32::UI::WindowsAndMessaging::AllowSetForegroundWindow;
            // The launcher's click lets the selected child take focus.
            if unsafe { AllowSetForegroundWindow(child.id()) } == 0 {
                log::debug!(
                    "could not grant viewer foreground access: {}",
                    std::io::Error::last_os_error()
                );
            }
        }

        if let Some(xid) = launcher_xid {
            self.command(&format!("show {xid}"));
        } else {
            self.command("show");
        }
    }

    fn status(&self) -> Status {
        self.status.lock().unwrap().clone()
    }

    fn display_state(&self, running: bool, status: &Status) -> String {
        if running {
            return status.text.clone();
        }
        if self.stopped {
            return self.exited.clone().unwrap_or_else(|| "Stopped".into());
        }
        // Check live status even after exit so the last log line (such as a
        // refusal error or "session ended: <device> took over this desktop")
        // is shown even if the reader thread delivers it after `try_wait`.
        if let Some(error) = &status.error {
            return error.clone();
        }
        if status.text.starts_with("Ended: ") {
            return status.text.clone();
        }
        self.exited.clone().unwrap_or_else(|| status.text.clone())
    }

    fn running(&mut self) -> bool {
        if self.exited.is_some() {
            return false;
        }
        let Some(child) = self.child.as_mut() else {
            return false;
        };
        match child.try_wait() {
            Ok(None) => true,
            Ok(Some(code)) => {
                let s = self.status();
                self.exited = Some(match s.error {
                    Some(e) => e,
                    None if code.success() => "Ended".into(),
                    None => format!("Stopped ({code})"),
                });
                false
            }
            Err(e) => {
                self.exited = Some(e.to_string());
                false
            }
        }
    }

    /// Asks the process to finish cleanly, so the other side hears goodbye,
    /// and forces it after two seconds.
    fn stop(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        self.stopped = true;
        self.exited.get_or_insert_with(|| "Stopped".into());
        self.stdin = None;
        std::thread::spawn(move || {
            #[cfg(unix)]
            {
                if let Ok(pid) = libc::pid_t::try_from(child.id()) {
                    // SAFETY: `pid` belongs to this live child process.
                    unsafe {
                        libc::kill(pid, libc::SIGINT);
                    }
                }
                let deadline = Instant::now() + Duration::from_secs(2);
                while Instant::now() < deadline {
                    if matches!(child.try_wait(), Ok(Some(_))) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
            let _ = child.kill();
            let _ = child.wait();
        });
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Folds one of a child's log lines into its status. Returns whether the
/// status shown changed.
fn apply_line(s: &mut Status, level: &str, msg: &str, interpret: fn(&mut Status, &str)) -> bool {
    let before = s.clone();
    if level == "ERROR" {
        s.error = Some(msg.to_string());
    }
    interpret(s, msg);
    *s != before
}

/// `[2026-11-29T01:25:43Z INFO ] message` → ("INFO", "message").
pub(crate) fn split_log_line(line: &str) -> (&str, &str) {
    if let Some(rest) = line.strip_prefix('[')
        && let Some((head, msg)) = rest.split_once("] ")
    {
        let level = head.split_whitespace().nth(1).unwrap_or("");
        return (level, msg);
    }
    ("", line)
}

fn interpret_session(s: &mut Status, msg: &str) {
    if let Some(json) = msg.strip_prefix("transfer source ") {
        if let Ok(source) = serde_json::from_str(json) {
            let t = s.transfer.get_or_insert_with(TransferStatus::default);
            t.source = source;
            t.folder_activity = None;
            t.percent = None;
            t.progress.clear();
            t.eta.clear();
        }
    } else if let Some(json) = msg.strip_prefix("folder activity ") {
        if let Ok(activity) = serde_json::from_str::<crate::transfer::FolderActivity>(json) {
            let t = s.transfer.get_or_insert_with(TransferStatus::default);
            t.folder_activity = Some(activity);
        }
    } else if msg.starts_with("connected to ") {
        s.text = "Connected".into();
        s.stats.clear();
        s.audio = msg.contains(", audio on, ");
        s.muted = false;
        if let Some((_, via)) = msg.rsplit_once(" over ")
            && let Some((route, _)) = via.split_once(": ")
        {
            s.route = route.to_owned();
        }
        if let Some((_, after)) = msg.rsplit_once(" over ")
            && let Some((_, mode)) = after.split_once(": ")
            && let Some((size, _)) = mode.split_once(" at ")
        {
            s.size = size.replace('x', " × ");
        }
    } else if msg == "audio muted" || msg == "audio unmuted" {
        s.muted = msg == "audio muted";
    } else if msg.starts_with("no audio playback") {
        s.audio = false;
    } else if (msg.starts_with("the connection dropped")
        || msg.starts_with("still reconnecting to ")
        || ((msg.starts_with("sending ") || msg.starts_with("getting "))
            && msg.contains(": the connection dropped (")
            && msg.ends_with("), reconnecting…")))
        && let Some(t) = &mut s.transfer
    {
        s.text = "Reconnecting…".into();
        t.eta.clear();
        if let Some(activity) = &mut t.folder_activity {
            activity.file = None;
        }
    } else if matches!(
        msg,
        "connection timed out, reconnecting…" | "video playback failed, reconnecting…"
    ) {
        s.text = "Reconnecting…".into();
        s.stats.clear();
        s.audio = false;
    } else if msg.contains(" fps, ") {
        s.stats = msg.to_string();
    } else if let Some(reason) = msg.strip_prefix("session ended: ") {
        s.text = format!("Ended: {reason}");
    } else if msg.starts_with("Tailscale is relaying") {
        s.relayed = true;
        s.text = "Connected through a Tailscale relay (slower)".into();
    } else if msg.starts_with("LAN unavailable") {
        s.text = "No shared LAN, trying Tailscale…".into();
    } else if let Some(rest) = msg.strip_prefix("syncing ") {
        s.text = "Syncing".into();
        // "<source> to <destination> over <route>"
        let what = match rest.rsplit_once(" over ") {
            Some((what, route)) => {
                s.route = route.to_owned();
                s.stats = what.to_owned();
                what
            }
            None => {
                s.stats = rest.to_owned();
                rest
            }
        };
        if let Some((source, dest)) = what.split_once(" to ") {
            let t = s.transfer.get_or_insert_with(TransferStatus::default);
            if let Some((host, folder)) = split_remote_spec(dest) {
                t.pull = false;
                t.remote = host.to_owned();
                t.destination = folder.to_owned();
            } else if let Some((host, _)) = split_remote_spec(source) {
                t.pull = true;
                t.remote = host.to_owned();
                t.destination = dest.to_owned();
            }
        }
    } else if msg.starts_with("in sync") {
        s.text = "In sync".into();
        s.files = msg.to_string();
        if let Some(t) = &mut s.transfer {
            t.percent = Some(100);
            t.eta.clear();
        }
    } else if msg.starts_with("not fully in sync") {
        s.text = "Some changes failed".into();
        s.files = msg.to_string();
        if let Some(t) = &mut s.transfer {
            t.eta.clear();
        }
    } else if msg.starts_with("watching ") {
        s.text = "Watching for changes".into();
        if let Some(t) = &mut s.transfer {
            t.eta.clear();
        }
    } else if [
        "synced ",
        "deleted ",
        "created ",
        "receiving ",
        "could not sync ",
        "could not delete ",
    ]
    .iter()
    .any(|p| msg.starts_with(p))
    {
        s.files = msg.to_string();
        if let Some(rest) = msg.strip_prefix("receiving ") {
            apply_transfer_progress(s, true, rest);
        }
    } else if let Some(rest) = msg.strip_prefix("sending to ") {
        s.text = "Sending files".into();
        // "<host> over <route>, which saves files in <folder>"
        match rest.split_once(" over ").and_then(|(host, after)| {
            let (route, folder) = after.split_once(", which saves files in ")?;
            Some((host, route, folder))
        }) {
            Some((host, route, folder)) => {
                s.route = route.to_owned();
                s.stats = format!("to {host}, into {folder}");
                let t = s.transfer.get_or_insert_with(TransferStatus::default);
                t.pull = false;
                t.remote = host.to_owned();
                t.destination = folder.to_owned();
            }
            None => s.stats = format!("to {rest}"),
        }
    } else if let Some(rest) = msg.strip_prefix("getting ") {
        s.text = "Getting files".into();
        let what = match rest.rsplit_once(" over ") {
            Some((what, route)) => {
                s.route = route.to_owned();
                s.stats = what.to_owned();
                what
            }
            None => {
                s.stats = rest.to_owned();
                rest
            }
        };
        let is_folder = what.starts_with("folder ");
        let what = what.strip_prefix("folder ").unwrap_or(what);
        if let Some((src, dest)) = what.rsplit_once(" to ") {
            let t = s.transfer.get_or_insert_with(TransferStatus::default);
            t.pull = true;
            t.destination = dest.to_owned();
            let src = strip_trailing_parens(src);
            if let Some((host, remote_path)) = split_remote_spec(src) {
                t.remote = host.to_owned();
                let leaf = remote_leaf(remote_path);
                t.file = if is_folder && !leaf.ends_with('/') {
                    format!("{leaf}/")
                } else {
                    leaf.to_owned()
                };
            }
            if is_folder {
                t.percent = Some(0);
            }
        }
    } else if msg.starts_with("sending ")
        || msg.starts_with("sent ")
        || msg.starts_with("skipped ")
        || msg.starts_with("skipping ")
        || msg.starts_with("verifying ")
        || msg.starts_with("could not send ")
        || msg.starts_with("received ")
    {
        s.files = msg.to_string();
        if let Some(rest) = msg.strip_prefix("sending folder ") {
            let t = s.transfer.get_or_insert_with(TransferStatus::default);
            t.pull = false;
            t.file = format!("{rest}/");
            t.percent = Some(0);
            t.progress.clear();
            t.eta.clear();
            if t.item_total.is_some() {
                t.item_index = Some(t.item_index.unwrap_or(0) + 1);
            }
        } else if let Some(rest) = msg.strip_prefix("sending ") {
            apply_transfer_progress(s, false, rest);
        } else if msg.starts_with("verifying ") {
            s.text = "Verifying…".into();
            if let Some(t) = &mut s.transfer {
                t.eta.clear();
            }
        } else if msg.starts_with("sent ") || msg.starts_with("received ") {
            if let Some(t) = &mut s.transfer {
                t.percent = Some(100);
                t.eta.clear();
                if !t.file.is_empty() && !t.completed_items.contains(&t.file) {
                    t.completed_items.push(t.file.clone());
                }
            }
        } else if msg.starts_with("skipped ") {
            if let Some(t) = &mut s.transfer {
                t.percent = Some(100);
                t.eta.clear();
                if !t.file.is_empty() && !t.skipped_items.contains(&t.file) {
                    t.skipped_items.push(t.file.clone());
                }
            }
        } else if msg.starts_with("could not send ")
            && let Some(t) = &mut s.transfer
        {
            t.eta.clear();
        }
    }
}

/// Splits `"host:/path"` into `("host", "/path")`, ignoring Windows drive
/// prefixes like `"C:\..."`.
fn split_remote_spec(spec: &str) -> Option<(&str, &str)> {
    let (host, rest) = spec.split_once(':')?;
    if host.len() <= 1 || host.contains(['/', '\\', ' ']) || rest.is_empty() {
        return None;
    }
    Some((host, rest))
}

fn strip_trailing_parens(text: &str) -> &str {
    match text.rsplit_once(" (") {
        Some((head, tail)) if tail.ends_with(')') => head,
        _ => text,
    }
}

fn remote_leaf(path: &str) -> &str {
    path.trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(path)
}

/// Parses `"<name>: 42%, 420 MB of 1.0 GB, 50 MB/s, about 12 s left"`,
/// `"<name>: resuming at ..."`, or `"<name> (1.0 GB)"` into `Status.transfer`.
fn apply_transfer_progress(s: &mut Status, pull: bool, rest: &str) {
    let t = s.transfer.get_or_insert_with(TransferStatus::default);
    t.pull = pull;
    if let Some((name, detail)) = rest.rsplit_once(": ") {
        t.file = name.to_owned();
        if let Some(resuming) = detail.strip_prefix("resuming at ") {
            if let Some((pct_str, bytes_str)) = resuming.split_once("%, ") {
                t.percent = pct_str.parse::<u8>().ok().map(|p| p.min(100));
                t.progress = format!("resuming · {bytes_str}");
            } else {
                t.progress = format!("resuming · {resuming}");
            }
            t.eta.clear();
            return;
        }
        if let Some((pct, progress, eta)) = parse_progress_detail(detail) {
            s.text = if pull {
                "Receiving files"
            } else {
                "Sending files"
            }
            .into();
            t.percent = Some(pct);
            t.progress = progress;
            t.eta = eta;
        } else {
            t.eta.clear();
        }
        return;
    }
    // Announcement line: "sending movie.mkv (1.0 GB)"
    let (name, size_text) = match rest.rsplit_once(" (") {
        Some((name, tail)) if tail.ends_with(')') => (name, &tail[..tail.len() - 1]),
        _ => (rest, ""),
    };
    if t.item_total.is_some() {
        t.item_index = Some(t.item_index.unwrap_or(0) + 1);
    }
    t.file = name.to_owned();
    t.percent = Some(0);
    t.progress = size_text.to_owned();
    t.eta.clear();
}

/// Parses `"42%, 420 MB of 1.0 GB, 50 MB/s, about 12 s left"` into
/// `(42, "420 MB of 1.0 GB · 50 MB/s", "about 12 s left")`.
fn parse_progress_detail(detail: &str) -> Option<(u8, String, String)> {
    let (pct_str, after_pct) = detail.split_once("%, ")?;
    let pct = pct_str.parse::<u8>().ok()?.min(100);
    let mut parts = after_pct.split(", ");
    let bytes_part = parts.next()?;
    let rate_part = parts.next().unwrap_or("");
    let eta_part = parts.next().filter(|p| p.ends_with(" left")).unwrap_or("");
    let progress = if rate_part.is_empty() {
        bytes_part.to_owned()
    } else {
        format!("{bytes_part} · {rate_part}")
    };
    Some((pct, progress, eta_part.to_owned()))
}

/// Parses foreground host log lines (used on macOS where there is no background
/// host control socket) so the host launcher also displays live transfers and ETAs.
#[cfg_attr(any(target_os = "linux", windows), allow(dead_code))]
fn interpret_foreground_host(s: &mut Status, msg: &str) {
    if msg.starts_with(crate::telemetry::host::HostTimingSnapshot::LOG_PREFIX) {
        return;
    }
    s.text = msg.to_owned();
    if let Some(rest) = msg.strip_prefix("receiving ")
        && let Some((head, detail)) = rest.split_once(": ")
        && let Some((file_and_peer, folder)) = head.rsplit_once(" into ")
        && let Some((file, peer)) = file_and_peer.rsplit_once(" from ")
        && let Some((pct, progress, eta)) = parse_progress_detail(detail)
    {
        upsert_foreground_transfer(
            &mut s.host_transfers,
            crate::transfer::Direction::Incoming,
            peer,
            file,
            folder,
            pct,
            &progress,
            &eta,
        );
        return;
    }
    if let Some(rest) = msg.strip_prefix("sending ")
        && let Some((head, detail)) = rest.split_once(": ")
        && let Some((file_and_peer, folder)) = head.rsplit_once(" from ")
        && let Some((file, peer)) = file_and_peer.rsplit_once(" to ")
        && let Some((pct, progress, eta)) = parse_progress_detail(detail)
    {
        upsert_foreground_transfer(
            &mut s.host_transfers,
            crate::transfer::Direction::Outgoing,
            peer,
            file,
            folder,
            pct,
            &progress,
            &eta,
        );
        return;
    }
    if let Some(rest) = msg.strip_prefix("received ")
        && let Some((before_in, _)) = rest.rsplit_once(" in ")
        && let Some((file_and_size, peer)) = before_in.rsplit_once(" from ")
    {
        let file = strip_trailing_parens(file_and_size);
        s.host_transfers.retain(|t| {
            !(t.direction == crate::transfer::Direction::Incoming
                && t.peer == peer
                && t.file == file)
        });
        return;
    }
    if let Some(rest) = msg.strip_prefix("could not receive ")
        && let Some((before_err, _)) = rest.split_once(": ")
        && let Some((file, peer)) = before_err.rsplit_once(" from ")
    {
        s.host_transfers.retain(|t| {
            !(t.direction == crate::transfer::Direction::Incoming
                && t.peer == peer
                && t.file == file)
        });
        return;
    }
    if let Some(rest) = msg.strip_prefix("could not send ")
        && let Some((before_err, _)) = rest.split_once(": ")
        && let Some((file, peer)) = before_err.rsplit_once(" to ")
    {
        s.host_transfers.retain(|t| {
            !(t.direction == crate::transfer::Direction::Outgoing
                && t.peer == peer
                && t.file == file)
        });
        return;
    }
    if let Some(rest) = msg.strip_prefix("sent ")
        && let Some((file_and_size, peer)) = rest.rsplit_once(" to ")
    {
        let file = strip_trailing_parens(file_and_size);
        s.host_transfers.retain(|t| {
            !(t.direction == crate::transfer::Direction::Outgoing
                && t.peer == peer
                && t.file == file)
        });
    }
}

#[cfg_attr(any(target_os = "linux", windows), allow(dead_code))]
#[allow(clippy::too_many_arguments)]
fn upsert_foreground_transfer(
    transfers: &mut Vec<crate::transfer::ActiveTransfer>,
    direction: crate::transfer::Direction,
    peer: &str,
    file: &str,
    folder: &str,
    pct: u8,
    progress: &str,
    eta: &str,
) {
    let eta_secs = parse_eta_secs(eta);
    let (done, total, bytes_per_sec) =
        parse_progress_bytes(progress).unwrap_or((u64::from(pct), 0, 0));
    if let Some(existing) = transfers
        .iter_mut()
        .find(|t| t.direction == direction && t.peer == peer && t.file == file)
    {
        existing.done = done;
        existing.total = total;
        existing.bytes_per_sec = bytes_per_sec;
        existing.eta_secs = eta_secs;
        existing.folder = folder.to_owned();
        return;
    }
    let id = transfers.iter().map(|t| t.id).max().unwrap_or(0) + 1;
    transfers.push(crate::transfer::ActiveTransfer {
        id,
        direction,
        peer: peer.to_owned(),
        file: file.to_owned(),
        folder: folder.to_owned(),
        done,
        total,
        bytes_per_sec,
        eta_secs,
    });
}

/// Parses `"400 MB of 1.0 GB · 50 MB/s"` into `(done, total, bytes_per_sec)`.
#[cfg_attr(any(target_os = "linux", windows), allow(dead_code))]
fn parse_progress_bytes(progress: &str) -> Option<(u64, u64, u64)> {
    let (bytes_part, rate_part) = match progress.split_once(" · ") {
        Some((b, r)) => (b, Some(r)),
        None => (progress, None),
    };
    let (done_str, total_str) = bytes_part.split_once(" of ")?;
    let done = parse_size_bytes(done_str)?;
    let total = parse_size_bytes(total_str)?;
    let rate = rate_part
        .and_then(|r| r.strip_suffix("/s"))
        .and_then(parse_size_bytes)
        .unwrap_or(0);
    Some((done, total, rate))
}

#[cfg_attr(any(target_os = "linux", windows), allow(dead_code))]
fn parse_size_bytes(text: &str) -> Option<u64> {
    let (num, unit) = text.trim().split_once(' ')?;
    let value: f64 = num.parse().ok()?;
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    let scale: f64 = match unit.trim() {
        "B" => 1.0,
        "KB" => 1024.0,
        "MB" => 1024.0 * 1024.0,
        "GB" => 1024.0 * 1024.0 * 1024.0,
        "TB" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };
    Some((value * scale).round() as u64)
}

#[cfg_attr(any(target_os = "linux", windows), allow(dead_code))]
fn parse_eta_secs(eta: &str) -> Option<u64> {
    let body = eta.strip_prefix("about ")?.strip_suffix(" left")?;
    if let Some(s) = body.strip_suffix(" s") {
        s.parse::<u64>().ok()
    } else if let Some(m) = body.strip_suffix(" min") {
        m.parse::<u64>().ok().map(|m| m * 60)
    } else if let Some(h) = body.strip_suffix(" h") {
        h.parse::<f64>().ok().map(|h| (h * 3600.0).round() as u64)
    } else {
        None
    }
}

struct Session {
    id: u64,
    device: String,
    mode: &'static str,
    proc: Proc,
}

impl Session {
    fn is_desktop(&self) -> bool {
        matches!(self.mode, "Work" | "Game" | "Video")
    }

    fn is_transfer(&self) -> bool {
        matches!(self.mode, "File transfer" | "Folder sync")
    }
}

/// What a native file dialog is choosing.
#[derive(Clone, Copy, PartialEq)]
enum Pick {
    /// Where received files are saved on this computer.
    ReceivedFolder,
}

/// The device the workspace shows.
#[derive(Default)]
struct Selection {
    device: String,
}

/// The selected device's CPU and GPU load, while it is hosting.
struct LoadWatch {
    device: String,
    port: u16,
    route: Route,
    watcher: crate::load::Watcher,
}

struct Gui {
    /// Restart and focus requests, when this window is the launcher.
    launcher: Option<launcher::Signals>,
    rt: tokio::runtime::Runtime,
    tailnet: Arc<Mutex<Tailnet>>,
    last_refresh: Option<Instant>,
    manual_target: bool,
    filter: String,
    host_settings: bool,
    selection: Selection,
    view_only: bool,
    /// Whether Game mode sessions start in borderless fullscreen.
    game_fullscreen: bool,
    /// Per-device remote mode (`Work` or `Game`), keyed by lowercase device name.
    profiles: HashMap<String, Profile>,
    /// Fallback mode for devices without a saved choice yet.
    default_profile: Profile,
    /// "Connect over" for the selected device: its shared choice (`routes`)
    /// when there is one, otherwise the last route used.
    route: Route,
    /// The device `route` was last read for, and when.
    route_for: String,
    route_read: Option<Instant>,
    address: String,
    settings: Settings,
    received_folder: String,
    remote_port: u16,
    capabilities: Result<media::Capabilities>,
    decoder: String,
    host: hosting::State,
    host_transfers: Vec<crate::transfer::ActiveTransfer>,
    /// Optional file-transfer speed limit in MB/s (`None` = unlimited).
    transfer_speed_limit_mbps: Option<f64>,
    /// Draft text for custom speed limit entry in the UI.
    speed_limit_input: String,
    /// Open Variant C two-pane file browser, when active.
    two_pane: Option<files::TwoPaneBrowser>,
    /// Background 1-to-1 folder sync & deep verify state (persists across navigation).
    folder_sync: files::FolderSyncState,
    #[cfg(any(target_os = "linux", windows))]
    registration: String,
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    host_job: Option<tokio::sync::oneshot::Receiver<Result<()>>>,
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    host_poll: Option<
        tokio::sync::oneshot::Receiver<(
            Result<hosting::State>,
            Vec<crate::transfer::ActiveTransfer>,
        )>,
    >,
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    last_host_poll: Option<Instant>,
    sessions: Vec<Session>,
    next_session_id: u64,
    terminal: terminal::Pane,
    /// The folder on each host that files sent from here go to, when it
    /// isn't the host's own received-files folder.
    send_folders: HashMap<String, String>,
    /// Folders backed up to a host on a schedule while the launcher is open.
    backups: backups::Backups,
    wake_settings: HashMap<String, power::WakeSettings>,
    power_dialog: Option<power::Dialog>,
    remote_host_job: Option<(
        String,
        bool,
        tokio::sync::oneshot::Receiver<Result<&'static str>>,
    )>,
    /// A Disconnect request sent to a host: the device and its answer.
    end_session_job: Option<(String, tokio::sync::oneshot::Receiver<Result<bool>>)>,
    phone_pairing: Option<phone::Pairing>,
    /// The open native file dialog and what it is for.
    picking: Option<(Pick, tokio::sync::oneshot::Receiver<Vec<PathBuf>>)>,
    /// The Setup dialog and the `cl config` run it shows.
    setup: setup::Setup,
    show_setup: bool,
    /// Configure Tailscale through its CLI.
    tailscale: tailscale::Dialog,
    #[cfg(any(target_os = "linux", windows))]
    internet_sharing: internet_sharing::Sharing,
    /// `cl host`, where there is no background host to start.
    #[cfg(not(any(target_os = "linux", windows)))]
    foreground_host: Option<Proc>,
    /// The selected device's screen, while it is hosting.
    preview: Option<screen::Preview>,
    load: Option<LoadWatch>,
    log: Log,
    show_log: bool,
    debug_logs: bool,
    save_preferences: bool,
    notice: Option<String>,
    /// "Check for updates" and the update it may be installing.
    updates: updates::Updates,
    remote_updates: Vec<updates::RemoteUpdate>,
    /// What the launcher watches to update by itself.
    update_watch: updates::Watch,
    /// Data every Computer Link process on this computer moves.
    meter: traffic::Meter,
    /// The Ethernet and Wi-Fi links, and when they were last read.
    links: Vec<traffic::Link>,
    links_read: Option<Instant>,
}

impl Gui {
    fn new(cc: &eframe::CreationContext<'_>) -> Result<Self> {
        theme::apply(&cc.egui_ctx);

        let stored = |key: &str| cc.storage.and_then(|s| s.get_string(key));
        let stored_port = |key| {
            stored(key)
                .and_then(|value| value.parse::<u16>().ok())
                .filter(|&port| port != 0)
                .unwrap_or(proto::DEFAULT_PORT)
        };
        let (settings, notice) = match Settings::read() {
            Ok(settings) => (settings, None),
            Err(e) => (Settings::default(), Some(format!("{e:#}"))),
        };
        Ok(Self {
            launcher: None,
            rt: tokio::runtime::Runtime::new()?,
            tailnet: Arc::default(),
            last_refresh: None,
            manual_target: false,
            filter: String::new(),
            host_settings: false,
            selection: Selection::default(),
            view_only: stored("view_only").as_deref() == Some("true"),
            game_fullscreen: stored("game_fullscreen").as_deref() != Some("false"),
            profiles: stored("profiles")
                .and_then(|json| serde_json::from_str(&json).ok())
                .unwrap_or_default(),
            default_profile: stored("profile")
                .as_deref()
                .and_then(Profile::from_arg)
                .unwrap_or(Profile::Work),
            route: stored("route")
                .as_deref()
                .and_then(Route::from_arg)
                .unwrap_or_default(),
            route_for: String::new(),
            route_read: None,
            address: String::new(),
            settings,
            received_folder: String::new(),
            remote_port: stored_port("remote_port"),
            capabilities: media::Capabilities::detect(),
            decoder: stored("decoder").unwrap_or_default(),
            host: hosting::State::Stopped,
            host_transfers: Vec::new(),
            transfer_speed_limit_mbps: stored("transfer_speed_limit_mbps")
                .and_then(|v| v.parse::<f64>().ok())
                .filter(|v| v.is_finite() && *v > 0.0),
            speed_limit_input: String::new(),
            two_pane: None,
            folder_sync: files::FolderSyncState::default(),
            #[cfg(any(target_os = "linux", windows))]
            registration: String::new(),
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            host_job: None,
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            host_poll: None,
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            last_host_poll: None,
            sessions: Vec::new(),
            next_session_id: 1,
            terminal: terminal::Pane::new(
                stored("terminal_open").as_deref() != Some("false"),
                stored("terminal_zoom").and_then(|z| z.parse().ok()),
            ),
            send_folders: stored("send_folders")
                .and_then(|json| serde_json::from_str(&json).ok())
                .unwrap_or_default(),
            backups: backups::Backups::default(),
            wake_settings: stored("wake_settings")
                .and_then(|json| serde_json::from_str(&json).ok())
                .unwrap_or_default(),
            power_dialog: None,
            remote_host_job: None,
            end_session_job: None,
            phone_pairing: None,
            picking: None,
            setup: setup::Setup::default(),
            show_setup: false,
            tailscale: tailscale::Dialog::default(),
            #[cfg(any(target_os = "linux", windows))]
            internet_sharing: internet_sharing::Sharing::default(),
            #[cfg(not(any(target_os = "linux", windows)))]
            foreground_host: None,
            preview: None,
            load: None,
            log: Arc::default(),
            show_log: false,
            debug_logs: stored("debug_logs").as_deref() == Some("true"),
            save_preferences: true,
            notice,
            updates: updates::Updates::default(),
            remote_updates: Vec::new(),
            update_watch: updates::Watch::default(),
            meter: traffic::Meter::default(),
            links: Vec::new(),
            links_read: None,
        })
    }

    fn launch(&mut self, ctx: &egui::Context, launch: Launch) {
        self.save_preferences = false;
        self.remote_port = launch.port;
        self.manual_target = true;
        self.selection.device = launch.address.clone();
        self.view_only = launch.view_only;
        self.connect(ctx, launch.address.clone(), launch.address);
    }

    /// Reloads the device list from Tailscale and asks each online device
    /// whether it is hosting. Devices with a saved LAN pairing are also asked
    /// over the LAN when Tailscale can't reach them, and stay listed while
    /// Tailscale isn't running.
    fn refresh(&mut self, ctx: egui::Context, force: bool) {
        let state = self.tailnet.clone();
        let port = self.remote_port;
        {
            let mut s = state.lock().unwrap();
            if s.refreshing {
                if force {
                    s.pending_refresh = true;
                }
                return;
            }
            let force = force || std::mem::take(&mut s.pending_refresh);
            if s.port != Some(port) {
                s.port = Some(port);
                for device in Arc::make_mut(&mut s.devices) {
                    if device.node.online {
                        device.app = AppState::Checking;
                    }
                }
            } else if !force
                && self
                    .last_refresh
                    .is_some_and(|t| t.elapsed() < REFRESH_EVERY)
            {
                return;
            }
            s.refreshing = true;
        }
        self.last_refresh = Some(Instant::now());
        self.rt.spawn(async move {
            let (me, mut devices, error) = match tailnet::status().await {
                Ok(status) => {
                    let devices: Vec<Device> = status
                        .hosts()
                        .map(|p| Device {
                            node: p.clone(),
                            app: if p.online {
                                AppState::Checking
                            } else {
                                AppState::Offline
                            },
                            lan: None,
                            commit: None,
                            can_update: false,
                        })
                        .collect();
                    (Some(status.self_node.clone()), devices, None)
                }
                Err(e) => (None, Vec::new(), Some(format!("{e:#}"))),
            };
            let shields_up = tailnet::prefs().await.ok().is_some_and(|p| p.shields_up);
            let saved = tokio::task::spawn_blocking(saved::saved_hosts)
                .await
                .unwrap_or_default();
            for host in &saved {
                if !devices.iter().any(|d| d.node.matches_name(&host.name)) {
                    devices.push(Device {
                        node: host.node(),
                        app: AppState::Offline,
                        lan: None,
                        commit: None,
                        can_update: false,
                    });
                }
            }
            devices.sort_by(|a, b| {
                b.node
                    .online
                    .cmp(&a.node.online)
                    .then_with(|| a.node.short_name().cmp(b.node.short_name()))
            });
            {
                let mut t = state.lock().unwrap();
                // Keep the previous answers on screen until the new ones arrive.
                for d in &mut devices {
                    if let Some(old) = t
                        .devices
                        .iter()
                        .find(|o| o.node.short_name() == d.node.short_name())
                        && ((d.node.online && old.app != AppState::Offline) || old.lan.is_some())
                    {
                        d.app = old.app.clone();
                        d.lan = old.lan;
                        d.commit = old.commit.clone();
                        d.can_update = old.can_update;
                    }
                }
                if me.is_some() {
                    t.me = me;
                }
                t.error = error;
                t.shields_up = shields_up;
                t.devices = Arc::new(devices.clone());
            }
            ctx.request_repaint();

            let endpoint = net::client().ok();
            let probes: Vec<_> = devices
                .iter()
                .map(|d| {
                    let name = d.node.short_name().to_string();
                    let tailnet = d.node.ipv4().filter(|_| d.node.online);
                    let endpoint = endpoint.clone();
                    let saved = saved.iter().find(|s| s.matches(&name)).cloned();
                    tokio::spawn(async move {
                        let (mut app, mut commit, can_update) = match (tailnet, endpoint) {
                            (Some(ip), Some(endpoint)) => {
                                let addr = SocketAddr::new(ip, port);
                                let answer = tokio::time::timeout(
                                    Duration::from_secs(3),
                                    client::probe(&endpoint, addr, Some(&name)),
                                )
                                .await;
                                hosting_state(answer, true)
                            }
                            (Some(_), None) => (AppState::NotHosting, None, false),
                            (None, _) => (AppState::Offline, None, false),
                        };
                        let mut lan = None;
                        if !matches!(app, AppState::Ready | AppState::Busy)
                            && let Some(saved) = saved
                        {
                            let answer = tokio::time::timeout(
                                Duration::from_secs(3),
                                client::probe_lan(&saved, port, Some(&name)),
                            )
                            .await;
                            lan = answer
                                .as_ref()
                                .ok()
                                .and_then(|answer| answer.as_ref().ok())
                                .and_then(|probed| probed.lan_label);
                            let (over_lan, lan_commit, _) = hosting_state(answer, false);
                            if matches!(over_lan, AppState::Ready | AppState::Busy) {
                                (app, commit) = (over_lan, lan_commit);
                            }
                        }
                        (name, app, lan, commit, can_update)
                    })
                })
                .collect();
            for probe in probes {
                if let Ok((name, app, lan, commit, can_update)) = probe.await {
                    if let Some(d) = Arc::make_mut(&mut state.lock().unwrap().devices)
                        .iter_mut()
                        .find(|d| d.node.short_name() == name)
                    {
                        d.app = app;
                        d.lan = lan;
                        d.commit = commit;
                        d.can_update = can_update;
                    }
                    ctx.request_repaint();
                }
            }
            finish(&state, &ctx, |_| {});
        });

        fn hosting_state(
            answer: Result<Result<client::Probed>, tokio::time::error::Elapsed>,
            tailnet: bool,
        ) -> (AppState, Option<String>, bool) {
            match answer {
                Ok(Ok(p)) if p.info.busy => (AppState::Busy, p.commit, p.can_update),
                Ok(Ok(p)) => (AppState::Ready, p.commit, p.can_update),
                Ok(Err(e)) if tailnet && e.to_string().contains("refused") => {
                    (AppState::Refused(format!("{e:#}")), None, false)
                }
                _ => (AppState::NotHosting, None, false),
            }
        }
        fn finish(state: &Mutex<Tailnet>, ctx: &egui::Context, f: impl FnOnce(&mut Tailnet)) {
            let mut t = state.lock().unwrap();
            f(&mut t);
            t.refreshing = false;
            ctx.request_repaint();
        }
    }

    fn save_host_settings(&mut self, previous: Settings) {
        let edit = &self.settings;
        match Settings::update(|settings| {
            if edit.port != previous.port {
                settings.port = edit.port;
            }
            if edit.encoder != previous.encoder {
                settings.encoder.clone_from(&edit.encoder);
            }
            if edit.received != previous.received {
                settings.received.clone_from(&edit.received);
            }
            if edit.clipboard_sync != previous.clipboard_sync {
                settings.clipboard_sync = edit.clipboard_sync;
            }
            Ok(())
        }) {
            Ok(settings) => self.settings = settings,
            Err(e) => {
                self.settings = previous;
                self.notice = Some(format!("{e:#}"));
            }
        }
    }

    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    fn host_action(
        &mut self,
        ctx: &egui::Context,
        action: impl Future<Output = Result<()>> + Send + 'static,
    ) {
        let (done, job) = tokio::sync::oneshot::channel();
        self.host_job = Some(job);
        let ctx = ctx.clone();
        self.rt.spawn(async move {
            let _ = done.send(action.await);
            ctx.request_repaint();
        });
    }

    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    fn poll_host(&mut self, ctx: &egui::Context) {
        use tokio::sync::oneshot::error::TryRecvError;

        if let Some(job) = &mut self.host_job {
            match job.try_recv() {
                Err(TryRecvError::Empty) => return,
                result => {
                    self.host_job = None;
                    self.host_poll = None;
                    match result {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => self.notice = Some(format!("{e:#}")),
                        Err(e) => self.notice = Some(e.to_string()),
                    }
                    self.last_host_poll = None;
                }
            }
        }
        if let Some(poll) = &mut self.host_poll {
            match poll.try_recv() {
                Err(TryRecvError::Empty) => return,
                result => {
                    self.host_poll = None;
                    match result {
                        Ok((Ok(state), transfers)) => {
                            self.host = state;
                            self.host_transfers = transfers;
                        }
                        Ok((Err(e), _)) => {
                            self.host = hosting::State::Blocked(format!("{e:#}"));
                            self.host_transfers.clear();
                        }
                        Err(e) => {
                            self.host = hosting::State::Blocked(e.to_string());
                            self.host_transfers.clear();
                        }
                    }
                }
            }
        }
        if self
            .last_host_poll
            .is_some_and(|t| t.elapsed() < Duration::from_secs(1))
        {
            return;
        }
        self.last_host_poll = Some(Instant::now());
        // The control poll runs outside the UI thread.
        let (ready, poll) = tokio::sync::oneshot::channel();
        self.host_poll = Some(poll);
        let ctx = ctx.clone();
        self.rt.spawn(async move {
            let state = hosting::status().await;
            let transfers = if state.as_ref().is_ok_and(hosting::State::active) {
                hosting::transfers().await.unwrap_or_default()
            } else {
                Vec::new()
            };
            let _ = ready.send((state, transfers));
            ctx.request_repaint();
        });
        #[cfg(any(target_os = "linux", windows))]
        {
            if let Ok(settings) = Settings::read() {
                self.settings.autostart = settings.autostart;
            }
            self.registration = match hosting::startup_status(&self.settings) {
                Ok(text) => text.into(),
                Err(e) => e.to_string(),
            };
        }
    }

    pub(super) fn set_remote_hosting(
        &mut self,
        ctx: &egui::Context,
        device: String,
        target: String,
        enable: bool,
    ) {
        if self.remote_host_job.is_some() {
            return;
        }
        let port = self.remote_port;
        let (done, rx) = tokio::sync::oneshot::channel();
        self.remote_host_job = Some((device, enable, rx));
        let ctx = ctx.clone();
        self.rt.spawn(async move {
            let result = hosting::request_remote(&target, port, enable).await;
            let _ = done.send(result);
            ctx.request_repaint();
        });
    }

    pub(super) fn poll_remote_hosting(&mut self, ctx: &egui::Context) {
        let Some((device, enable, rx)) = &mut self.remote_host_job else {
            return;
        };
        match rx.try_recv() {
            Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {}
            result => {
                let device = device.clone();
                let enable = *enable;
                self.remote_host_job = None;
                match result {
                    Ok(Ok(msg)) => {
                        self.notice = None;
                        push_log(&self.log, format!("{device}: {msg}"));
                        self.refresh(ctx.clone(), true);
                    }
                    Ok(Err(e)) => {
                        let verb = if enable { "start" } else { "stop" };
                        let text = format!("Could not {verb} hosting on {device}: {e:#}");
                        push_log(&self.log, text.clone());
                        self.notice = Some(text);
                    }
                    Err(e) => {
                        self.notice = Some(e.to_string());
                    }
                }
            }
        }
    }

    /// Ends the desktop session on `device`: this launcher's own session
    /// there if it has one, otherwise whichever computer is in it.
    pub(super) fn end_session(&mut self, ctx: &egui::Context, device: String, target: String) {
        let mut stopped = false;
        for session in &mut self.sessions {
            if session.device == device && session.is_desktop() && session.proc.running() {
                session.proc.stop();
                stopped = true;
            }
        }
        if stopped || self.end_session_job.is_some() {
            return;
        }
        let port = self.remote_port;
        let (done, rx) = tokio::sync::oneshot::channel();
        self.end_session_job = Some((device, rx));
        let ctx = ctx.clone();
        self.rt.spawn(async move {
            let result = hosting::end_remote_session(&target, port).await;
            let _ = done.send(result);
            ctx.request_repaint();
        });
    }

    pub(super) fn poll_end_session(&mut self, ctx: &egui::Context) {
        let Some((device, rx)) = &mut self.end_session_job else {
            return;
        };
        let result = match rx.try_recv() {
            Err(tokio::sync::oneshot::error::TryRecvError::Empty) => return,
            Ok(result) => result,
            Err(e) => Err(e.into()),
        };
        let device = device.clone();
        self.end_session_job = None;
        match result {
            Ok(ended) => {
                self.notice = None;
                let msg = if ended {
                    "session disconnected."
                } else {
                    "no session was running."
                };
                push_log(&self.log, format!("{device}: {msg}"));
                self.refresh(ctx.clone(), true);
            }
            Err(e) => {
                let text = format!("Could not disconnect the session on {device}: {e:#}");
                push_log(&self.log, text.clone());
                self.notice = Some(text);
            }
        }
    }

    fn connect_args(&self, target: String) -> (Profile, Vec<String>) {
        let profile = self.profile_for(&target);
        let via = format!("--via={}", self.route_to(&target).as_arg());
        let mut args = vec![
            "connect".to_string(),
            target,
            "--profile".into(),
            profile.as_arg().into(),
            "--port".into(),
            self.remote_port.to_string(),
        ];
        let decoder = self.decoder.trim();
        if !decoder.is_empty() {
            args.push(format!("--decoder={decoder}"));
        }
        if self.view_only {
            args.push("--view-only".into());
        }
        if profile == Profile::Game {
            args.push(if self.game_fullscreen {
                "--fullscreen".into()
            } else {
                "--windowed".into()
            });
        }
        args.push(via);
        (profile, args)
    }

    fn connect(&mut self, ctx: &egui::Context, target: String, label: String) {
        let (profile, args) = self.connect_args(target);
        self.open_process(&args, label, profile.label(), None, ctx);
    }

    /// Active file transfers currently running on this computer's host.
    /// Also records incoming transfers that just finished so the receiver UI
    /// can show verified files with an Open action.
    fn active_host_transfers(&mut self) -> Vec<crate::transfer::ActiveTransfer> {
        #[cfg(any(target_os = "linux", windows))]
        {
            self.host_transfers.clone()
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        {
            if let Some(host) = &mut self.foreground_host
                && host.running()
            {
                host.status().host_transfers
            } else {
                self.host_transfers.clone()
            }
        }
    }

    /// Sends `paths` to `target` into `dest`, atomically replacing existing
    /// files with the same name so both folders converge to a 100% match.
    pub(super) fn send_paths_to_replace(
        &mut self,
        ctx: &egui::Context,
        target: String,
        label: String,
        paths: Vec<PathBuf>,
        dest: Option<String>,
    ) -> bool {
        self.send_paths_with_options(ctx, target, label, paths, dest, true)
    }

    fn send_paths_with_options(
        &mut self,
        ctx: &egui::Context,
        target: String,
        label: String,
        paths: Vec<PathBuf>,
        dest: Option<String>,
        replace: bool,
    ) -> bool {
        if paths.is_empty() {
            return false;
        }
        let route = self.route_to(&target);
        let item_total = paths.len();
        let items: Vec<String> = paths
            .iter()
            .filter_map(|p| {
                let name = p.file_name()?.to_string_lossy().into_owned();
                Some(if p.is_dir() { format!("{name}/") } else { name })
            })
            .collect();
        let first_file = items.first().cloned().unwrap_or_default();
        let args = send_args_with_options(
            &target,
            self.remote_port,
            route,
            &paths,
            dest.as_deref(),
            self.transfer_speed_limit_mbps,
            replace,
        );
        self.open_process(
            &args,
            label,
            "File transfer",
            Some(TransferStatus {
                remote: target,
                destination: dest.unwrap_or_else(|| "received-files folder".into()),
                file: first_file,
                items,
                item_total: (item_total > 1).then_some(item_total),
                ..TransferStatus::default()
            }),
            ctx,
        )
    }

    /// Downloads remote files or folders with `cl get --replace`, atomically
    /// replacing existing files with the same name so both folders converge.
    pub(super) fn get_files_replace(
        &mut self,
        ctx: &egui::Context,
        target: String,
        paths: Vec<String>,
        to: Option<String>,
    ) -> bool {
        self.get_files_with_options(ctx, target, paths, to, true)
    }

    fn get_files_with_options(
        &mut self,
        ctx: &egui::Context,
        target: String,
        paths: Vec<String>,
        to: Option<String>,
        replace: bool,
    ) -> bool {
        if paths.is_empty() {
            return false;
        }
        let route = self.route_to(&target);
        let item_total = paths.len();
        let items: Vec<String> = paths.iter().map(|p| remote_leaf(p).to_owned()).collect();
        let first_file = items.first().cloned().unwrap_or_default();
        let args = get_args_with_options(
            &target,
            self.remote_port,
            route,
            &paths,
            to.as_deref(),
            self.transfer_speed_limit_mbps,
            replace,
        );
        self.open_process(
            &args,
            target.clone(),
            "File transfer",
            Some(TransferStatus {
                pull: true,
                remote: target,
                destination: to.unwrap_or_else(|| "received-files folder".into()),
                file: first_file,
                items,
                item_total: (item_total > 1).then_some(item_total),
                ..TransferStatus::default()
            }),
            ctx,
        )
    }

    fn open_process(
        &mut self,
        args: &[String],
        label: String,
        mode: &'static str,
        transfer: Option<TransferStatus>,
        ctx: &egui::Context,
    ) -> bool {
        if self.update_installed() {
            // This program's file was replaced, so it can't start itself.
            self.notice = Some("Computer Link was updated. Click Restart to update first.".into());
            return false;
        }
        match Proc::spawn(
            args,
            label.clone(),
            self.debug_logs,
            self.log.clone(),
            ctx.clone(),
            interpret_session,
            Status {
                text: "Connecting…".into(),
                transfer,
                ..Status::default()
            },
        ) {
            Ok(p) => {
                let id = self.next_session_id;
                self.next_session_id += 1;
                self.sessions.push(Session {
                    id,
                    device: label,
                    mode,
                    proc: p,
                });
                true
            }
            Err(e) => {
                self.notice = Some(format!("{e:#}"));
                false
            }
        }
    }
}

/// `cl send` arguments for uploading `paths` to `target` into `to` (the host's
/// received-files folder when unset), with an optional speed limit in MB/s.
#[cfg_attr(not(test), allow(dead_code))]
fn send_args(
    target: &str,
    port: u16,
    route: Route,
    paths: &[PathBuf],
    to: Option<&str>,
    limit_mbps: Option<f64>,
) -> Vec<String> {
    send_args_with_options(target, port, route, paths, to, limit_mbps, false)
}

fn send_args_with_options(
    target: &str,
    port: u16,
    route: Route,
    paths: &[PathBuf],
    to: Option<&str>,
    limit_mbps: Option<f64>,
    replace: bool,
) -> Vec<String> {
    let mut args = vec![
        "send".to_string(),
        target.to_string(),
        "--port".into(),
        port.to_string(),
        format!("--via={}", route.as_arg()),
    ];
    if replace {
        args.push("--replace".into());
    }
    if let Some(mbps) = limit_mbps.filter(|v| v.is_finite() && *v > 0.0) {
        args.push(format!("--limit={}", format_speed_limit_arg(mbps)));
    }
    if let Some(folder) = to.filter(|f| !f.trim().is_empty()) {
        args.push(format!("--to={folder}"));
    }
    args.push("--".into());
    args.extend(paths.iter().map(|p| p.to_string_lossy().into_owned()));
    args
}

/// `cl get` arguments for downloading `paths` from `target` into `to` (this
/// computer's received-files folder when unset).
#[cfg_attr(not(test), allow(dead_code))]
fn get_args(
    target: &str,
    port: u16,
    route: Route,
    paths: &[String],
    to: Option<&str>,
) -> Vec<String> {
    get_args_with_options(target, port, route, paths, to, None, false)
}

#[cfg_attr(not(test), allow(dead_code))]
fn get_args_with_limit(
    target: &str,
    port: u16,
    route: Route,
    paths: &[String],
    to: Option<&str>,
    limit_mbps: Option<f64>,
) -> Vec<String> {
    get_args_with_options(target, port, route, paths, to, limit_mbps, false)
}

fn get_args_with_options(
    target: &str,
    port: u16,
    route: Route,
    paths: &[String],
    to: Option<&str>,
    limit_mbps: Option<f64>,
    replace: bool,
) -> Vec<String> {
    let mut args = vec![
        "get".to_string(),
        target.to_string(),
        "--port".into(),
        port.to_string(),
        format!("--via={}", route.as_arg()),
    ];
    if replace {
        args.push("--replace".into());
    }
    if let Some(mbps) = limit_mbps.filter(|v| v.is_finite() && *v > 0.0) {
        args.push(format!("--limit={}", format_speed_limit_arg(mbps)));
    }
    if let Some(folder) = to {
        args.push(format!("--to={folder}"));
    }
    args.push("--".into());
    args.extend(paths.iter().cloned());
    args
}

pub(super) fn format_speed_limit_arg(mbps: f64) -> String {
    if (mbps - mbps.round()).abs() < 1e-6 {
        format!("{}", mbps.round() as u64)
    } else {
        format!("{mbps:.1}")
    }
}

/// Opens a local file or folder in the operating system's default file manager
/// or application (Linux, macOS, and Windows).
pub(super) fn open_in_file_manager(path: &std::path::Path) -> Result<()> {
    #[cfg(target_os = "linux")]
    let mut command = {
        let mut c = Command::new("xdg-open");
        c.arg(path);
        c
    };
    #[cfg(target_os = "macos")]
    let mut command = {
        let mut c = Command::new("open");
        c.arg(path);
        c
    };
    #[cfg(windows)]
    let mut command = {
        let mut c = Command::new("explorer");
        c.arg(path);
        c
    };
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    launcher::detach(&mut command);
    command
        .spawn()
        .with_context(|| format!("could not open {}", path.display()))?;
    Ok(())
}

impl eframe::App for Gui {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let Some(signals) = &mut self.launcher else {
            return;
        };
        let request = signals.poll();
        match request {
            Ok(Some(launcher::Request::Close)) => {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close)
            }
            Ok(Some(launcher::Request::RestartIfIdle)) if self.idle_for_restart() => {
                let agreed = self
                    .launcher
                    .as_mut()
                    .map(launcher::Signals::agree_to_close);
                match agreed {
                    Some(Ok(())) => {
                        push_log(&self.log, "restarting for `cl`".into());
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close)
                    }
                    Some(Err(e)) => log::warn!("Computer Link could not agree to restart: {e:#}"),
                    None => {}
                }
            }
            Ok(Some(launcher::Request::Focus | launcher::Request::RestartIfIdle)) => {
                #[cfg(target_os = "macos")]
                {
                    use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication};
                    #[allow(deprecated)]
                    let _ = NSRunningApplication::currentApplication().activateWithOptions(
                        NSApplicationActivationOptions::ActivateAllWindows
                            | NSApplicationActivationOptions::ActivateIgnoringOtherApps,
                    );
                }
                for command in [
                    egui::ViewportCommand::Visible(true),
                    egui::ViewportCommand::Minimized(false),
                    egui::ViewportCommand::Focus,
                    // Where the desktop refuses focus, this highlights the window instead.
                    egui::ViewportCommand::RequestUserAttention(
                        egui::UserAttentionType::Informational,
                    ),
                ] {
                    ctx.send_viewport_cmd(command);
                }
            }
            Ok(None) => {}
            Err(e) => {
                log::warn!("Computer Link stopped listening for restart requests: {e:#}");
                self.launcher = None;
                return;
            }
        }
        // Here rather than in `ui`, so backups also run while minimized.
        self.run_backups(ctx);
        ctx.request_repaint_after(launcher::Signals::EVERY);
    }

    fn persist_egui_memory(&self) -> bool {
        self.save_preferences
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        if !self.save_preferences {
            return;
        }
        storage.set_string("view_only", self.view_only.to_string());
        storage.set_string("game_fullscreen", self.game_fullscreen.to_string());
        storage.set_string("profile", self.default_profile.as_arg().into());
        if let Ok(json) = serde_json::to_string(&self.profiles) {
            storage.set_string("profiles", json);
        }
        storage.set_string("route", self.route.as_arg().into());
        storage.set_string("remote_port", self.remote_port.to_string());
        storage.set_string("decoder", self.decoder.clone());
        storage.set_string("debug_logs", self.debug_logs.to_string());
        storage.set_string("terminal_open", self.terminal.open.to_string());
        storage.set_string("terminal_zoom", self.terminal.zoom.to_string());
        if let Ok(json) = serde_json::to_string(&self.send_folders) {
            storage.set_string("send_folders", json);
        }
        if let Ok(json) = serde_json::to_string(&self.wake_settings) {
            storage.set_string("wake_settings", json);
        }
        storage.set_string(
            "transfer_speed_limit_mbps",
            self.transfer_speed_limit_mbps
                .map(format_speed_limit_arg)
                .unwrap_or_default(),
        );
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.refresh(ctx.clone(), false);
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        self.poll_host(&ctx);
        self.poll_updates(&ctx);
        self.poll_remote_updates();
        if self
            .links_read
            .is_none_or(|at| at.elapsed() >= Duration::from_secs(5))
        {
            self.links = traffic::links();
            self.links_read = Some(Instant::now());
        }
        self.follow_route();
        self.sample_traffic();
        self.take_picked();
        // Keep child-process state and timers current even when idle.
        ctx.request_repaint_after(Duration::from_secs(1));
        self.show(ui, frame);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        for s in &mut self.sessions {
            s.proc.stop();
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        if let Some(host) = &mut self.foreground_host {
            host.stop();
        }
        // Give children a moment to say goodbye before the launcher exits.
        std::thread::sleep(Duration::from_millis(300));
    }
}

impl Gui {
    /// The saved remote mode (`Work` or `Game`) for `device`, falling back to
    /// `default_profile` for devices without a saved choice yet.
    fn profile_for(&self, device: &str) -> Profile {
        let key = device.trim().to_ascii_lowercase();
        if key.is_empty() {
            return self.default_profile;
        }
        self.profiles
            .get(&key)
            .copied()
            .unwrap_or(self.default_profile)
    }

    fn set_profile_for(&mut self, device: &str, profile: Profile) {
        let key = device.trim().to_ascii_lowercase();
        if key.is_empty() {
            self.default_profile = profile;
        } else {
            self.profiles.insert(key, profile);
        }
    }

    /// Shows the selected device's shared "Connect over" choice: at once when
    /// the selection changes, and every couple of seconds after, since a probe
    /// or this computer's host may have brought a newer one from that device.
    fn follow_route(&mut self) {
        let device = &self.selection.device;
        if *device == self.route_for
            && self
                .route_read
                .is_some_and(|at| at.elapsed() < Duration::from_secs(2))
        {
            return;
        }
        self.route_for = device.clone();
        self.route_read = Some(Instant::now());
        if !self.manual_target
            && !device.is_empty()
            && let Some(choice) = crate::routes::get(device)
        {
            self.route = choice.route;
        }
    }

    /// The route to `device`: what "Connect over" shows when it is selected,
    /// otherwise its shared choice, falling back to the last route used.
    fn route_to(&self, device: &str) -> Route {
        if device == self.selection.device {
            return self.route;
        }
        crate::routes::get(device).map_or(self.route, |choice| choice.route)
    }

    /// Saves a "Connect over" change as the choice for the selected device,
    /// and probes now so the device hears about it.
    fn choose_route(&mut self, ctx: &egui::Context) {
        let device = self.selection.device.clone();
        if self.manual_target || device.is_empty() {
            return;
        }
        if let Err(e) = crate::routes::choose(&device, self.route) {
            self.notice = Some(format!("could not save the route for {device}: {e:#}"));
            return;
        }
        self.refresh(ctx.clone(), true);
    }

    /// Reads what Computer Link has moved, split by the link it went over.
    fn sample_traffic(&mut self) {
        // Tailscale peers reached directly: Tailscale address → the peer's
        // address on the network Tailscale's packets cross.
        let paths: HashMap<std::net::IpAddr, std::net::IpAddr> = {
            let t = self.tailnet.lock().unwrap();
            t.devices
                .iter()
                .filter_map(|d| {
                    let direct = d.node.cur_addr.parse::<SocketAddr>().ok()?;
                    Some(
                        d.node
                            .tailscale_ips
                            .iter()
                            .map(move |&ip| (ip, direct.ip())),
                    )
                })
                .flatten()
                .collect()
        };
        let links = &self.links;
        self.meter
            .sample(|remote| traffic::link_for(remote, &paths, links));
    }

    /// Saves `folder` as where received files go, or Downloads for `None`.
    fn set_received(&mut self, folder: Option<PathBuf>) {
        let folder = match folder {
            None => None,
            Some(path) if !path.is_absolute() => {
                self.notice = Some("Enter an absolute folder path.".into());
                return;
            }
            Some(path) => match path.canonicalize() {
                Ok(path) if path.is_dir() => Some(crate::transfer::simplify(path)),
                _ => {
                    self.notice = Some("The folder is unavailable.".into());
                    return;
                }
            },
        };
        if folder != self.settings.received {
            let previous = self.settings.clone();
            self.settings.received = folder;
            self.save_host_settings(previous);
        }
        self.received_folder.clear();
    }

    /// Opens a native file dialog for `what`, without blocking the window.
    fn pick(&mut self, ctx: &egui::Context, what: Pick) {
        if self.picking.is_some() {
            return;
        }
        let (done, picked) = tokio::sync::oneshot::channel();
        let ctx = ctx.clone();
        self.rt.spawn(async move {
            let dialog = rfd::AsyncFileDialog::new();
            let chosen: Vec<_> = match what {
                Pick::ReceivedFolder => dialog
                    .set_title("Folder for received files")
                    .pick_folder()
                    .await
                    .into_iter()
                    .collect(),
            };
            let _ = done.send(chosen.iter().map(|f| f.path().to_path_buf()).collect());
            ctx.request_repaint();
        });
        self.picking = Some((what, picked));
    }

    /// Takes what the file dialog chose, once it closes.
    fn take_picked(&mut self) {
        let Some((what, picked)) = &mut self.picking else {
            return;
        };
        let paths = match picked.try_recv() {
            Err(tokio::sync::oneshot::error::TryRecvError::Empty) => return,
            Ok(paths) => paths,
            Err(_) => Vec::new(),
        };
        let what = *what;
        self.picking = None;
        match what {
            Pick::ReceivedFolder => {
                if let Some(path) = paths.into_iter().next() {
                    self.set_received(Some(path));
                }
            }
        }
    }

    /// Closes this launcher and opens a new one, as `cl restart` does.
    fn restart_app(&mut self) {
        let result = std::env::current_exe().and_then(|exe| {
            let mut command = Command::new(exe);
            command
                .arg("restart")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null());
            launcher::detach(&mut command);
            command.spawn()
        });
        match result {
            Ok(_) => push_log(&self.log, "restarting Computer Link".into()),
            Err(e) => self.notice = Some(format!("Computer Link could not restart: {e:#}")),
        }
    }

    /// Whether this computer is currently hosting (background host or the
    /// launcher's foreground `cl host` process on macOS).
    pub(super) fn is_hosting(&mut self) -> bool {
        #[cfg(any(target_os = "linux", windows))]
        {
            self.host.active()
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        {
            self.foreground_host.as_mut().is_some_and(Proc::running) || self.host.active()
        }
    }

    /// Where there is no always-on supervisor, `cl host` runs either while this
    /// window is open or as a background host started remotely.
    #[cfg(not(any(target_os = "linux", windows)))]
    fn foreground_host_controls(&mut self, ui: &mut egui::Ui) {
        use egui::RichText;
        let fg_running = self.foreground_host.as_mut().is_some_and(Proc::running);
        let bg_running = self.host.active();
        let running = fg_running || bg_running;
        #[cfg(target_os = "macos")]
        let changing = self.host_job.is_some();
        #[cfg(not(target_os = "macos"))]
        let changing = false;
        let status = self.foreground_host.as_ref().map(Proc::status);
        let (text, detail, color) = if fg_running {
            (
                "Hosting while this window is open",
                status
                    .as_ref()
                    .map(|s| s.error.as_deref().unwrap_or(&s.text))
                    .unwrap_or(""),
                theme::GREEN,
            )
        } else if bg_running {
            match &self.host {
                hosting::State::Starting => ("Starting host…", "", theme::AMBER),
                hosting::State::Waiting(why) => {
                    ("Waiting for Tailscale", why.as_str(), theme::AMBER)
                }
                hosting::State::Ready(addr) => {
                    ("Ready for connections", addr.as_str(), theme::GREEN)
                }
                hosting::State::Busy(who) => {
                    ("Desktop session in progress", who.as_str(), theme::GREEN)
                }
                hosting::State::Blocked(why) => ("Hosting blocked", why.as_str(), theme::RED),
                hosting::State::Stopped => ("Hosting stopped", "", theme::FAINT),
            }
        } else if let Some(status) = &status {
            let color = if status.error.is_some() {
                theme::RED
            } else {
                theme::FAINT
            };
            (
                "Hosting stopped",
                status.error.as_deref().unwrap_or(&status.text),
                color,
            )
        } else {
            ("Hosting stopped", "", theme::FAINT)
        };
        ui.horizontal(|ui| {
            widgets::dot(ui, color);
            ui.label(RichText::new(text).font(theme::semibold(13.0)));
        });
        if !detail.is_empty() {
            ui.add(egui::Label::new(RichText::new(detail).small().color(theme::MUTED)).truncate())
                .on_hover_text(detail);
        }
        let action = if running {
            "Stop hosting"
        } else {
            "Start hosting"
        };
        let button = widgets::Button::new(action);
        let tip = if bg_running && !fg_running {
            "Stop the background host running on this computer"
        } else {
            "Hosting stops when Computer Link closes"
        };
        if ui
            .add_enabled(!changing, button)
            .on_hover_text(tip)
            .clicked()
        {
            if fg_running {
                if let Some(host) = &mut self.foreground_host {
                    host.stop();
                }
            } else if bg_running {
                #[cfg(target_os = "macos")]
                self.host_action(ui.ctx(), hosting::stop());
            } else if self.update_installed() {
                self.notice =
                    Some("Computer Link was updated — restart it before starting hosting.".into());
            } else {
                let spawned = Proc::spawn(
                    &["host".to_owned()],
                    "host".to_owned(),
                    self.debug_logs,
                    self.log.clone(),
                    ui.ctx().clone(),
                    interpret_foreground_host,
                    Status::default(),
                );
                match spawned {
                    Ok(host) => self.foreground_host = Some(host),
                    Err(e) => self.notice = Some(format!("{e:#}")),
                }
            }
        }
    }

    fn select_device(&mut self, target: &str, manual: bool) {
        self.two_pane = None;
        self.manual_target = manual;
        self.selection = Selection {
            device: target.to_owned(),
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_toolbar_toggle_restores_the_sidebar_preference() {
        #[derive(Default)]
        struct Storage(HashMap<String, String>);
        impl eframe::Storage for Storage {
            fn get_string(&self, key: &str) -> Option<String> {
                self.0.get(key).cloned()
            }
            fn set_string(&mut self, key: &str, value: String) {
                self.0.insert(key.into(), value);
            }
            fn remove_string(&mut self, key: &str) {
                self.0.remove(key);
            }
            fn flush(&mut self) {}
        }

        let ctx = egui::Context::default();
        let mut app = Gui::new(&eframe::CreationContext::_new_kittest(ctx.clone())).unwrap();
        app.last_refresh = Some(Instant::now());
        app.tailnet.lock().unwrap().port = Some(app.remote_port);
        let mut frame = eframe::Frame::_new_kittest();
        let render = |app: &mut Gui, frame: &mut eframe::Frame, width, events| {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(width, 850.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| eframe::App::ui(app, ui, frame),
            );
            output.textures_delta.clear();
            output
        };
        let find = |output: &egui::FullOutput, label, in_header: bool| {
            output.shapes.iter().find_map(|shape| match &shape.shape {
                egui::Shape::Text(t)
                    if t.galley.job.text == label && (t.pos.y < 48.0) == in_header =>
                {
                    Some(t.pos + t.galley.size() / 2.0)
                }
                _ => None,
            })
        };
        let toggle = |app: &mut Gui, frame: &mut eframe::Frame, width| {
            let output = render(app, frame, width, vec![]);
            let button = find(&output, "Terminal", true).expect("Terminal toggle in the header");
            for pressed in [true, false] {
                render(
                    app,
                    frame,
                    width,
                    vec![
                        egui::Event::PointerMoved(button),
                        egui::Event::PointerButton {
                            pos: button,
                            button: egui::PointerButton::Primary,
                            pressed,
                            modifiers: Default::default(),
                        },
                    ],
                );
            }
        };
        let restored_visibility = |app: &mut Gui| {
            let mut storage = Storage::default();
            eframe::App::save(app, &mut storage);
            let mut cc = eframe::CreationContext::_new_kittest(egui::Context::default());
            cc.storage = Some(&storage);
            Gui::new(&cc).unwrap().terminal.open
        };

        let output = render(&mut app, &mut frame, 1600.0, vec![]);
        let title = find(&output, "Terminal", false).expect("Terminal pane");
        let transfers = find(&output, "File transfers", false).expect("File transfers button");
        let screen = find(&output, "Screen", false).expect("Screen card");
        assert!(title.x > 900.0, "terminal should be on the right");
        assert!(
            transfers.x < title.x,
            "file transfers should be in the device toolbar, left of terminal"
        );
        assert!(
            transfers.y < screen.y,
            "file transfers should sit in the connection card above Screen"
        );
        assert!(restored_visibility(&mut app));
        toggle(&mut app, &mut frame, 1600.0);
        assert!(!app.terminal.open);
        toggle(&mut app, &mut frame, 1600.0);
        assert!(app.terminal.open);

        let output = render(&mut app, &mut frame, 560.0, vec![]);
        assert!(find(&output, "Terminal", false).unwrap().x < 560.0);
        assert!(find(&output, "Screen", false).is_none());
        toggle(&mut app, &mut frame, 560.0);
        let output = render(&mut app, &mut frame, 560.0, vec![]);
        assert!(find(&output, "Terminal", false).is_none());
        assert!(find(&output, "Screen", false).is_some());
        assert!(!restored_visibility(&mut app));
    }

    #[test]
    fn only_lines_that_change_the_status_count_as_changes() {
        let mut status = Status::default();
        let stats = "60 fps, 12 Mbit/s, round trip 4.0 ms";
        assert!(apply_line(&mut status, "INFO", stats, interpret_session));
        assert!(!apply_line(&mut status, "INFO", stats, interpret_session));
        assert!(!apply_line(
            &mut status,
            "DEBUG",
            "video bitrate now 30000 kbit/s",
            interpret_session
        ));
        assert!(apply_line(
            &mut status,
            "ERROR",
            "decoder failed",
            interpret_session
        ));
    }

    #[test]
    fn workspace_selection_keeps_queued_files() {
        let ctx = egui::Context::default();
        let mut app = Gui::new(&eframe::CreationContext::_new_kittest(ctx.clone())).unwrap();
        app.last_refresh = Some(Instant::now());
        let node = |name: &str| {
            serde_json::from_value(serde_json::json!({"HostName":name,"OS":"linux"})).unwrap()
        };
        {
            let mut tailnet = app.tailnet.lock().unwrap();
            tailnet.port = Some(app.remote_port);
            tailnet.devices = ["studio", "workshop"]
                .into_iter()
                .map(|name| Device {
                    node: node(name),
                    app: AppState::Offline,
                    lan: None,
                    commit: None,
                    can_update: false,
                })
                .collect::<Vec<_>>()
                .into();
        }
        let mut frame = eframe::Frame::_new_kittest();
        let render = |app: &mut Gui, frame: &mut eframe::Frame, width, events| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(width, 850.0),
                )),
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| eframe::App::ui(app, ui, frame));
            output.textures_delta.clear();
            output
        };
        render(&mut app, &mut frame, 1380.0, vec![]);
        assert_eq!(app.selection.device, "studio");
        let output = render(&mut app, &mut frame, 1380.0, vec![]);
        let pos = output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Text(t) if t.galley.job.text.starts_with("workshop") => {
                    Some(t.pos + egui::vec2(3.0, 3.0))
                }
                _ => None,
            })
            .expect("second device is visible");
        for pressed in [true, false] {
            render(
                &mut app,
                &mut frame,
                1380.0,
                vec![
                    egui::Event::PointerMoved(pos),
                    egui::Event::PointerButton {
                        pos,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: Default::default(),
                    },
                ],
            );
        }
        assert_eq!(app.selection.device, "workshop");
        render(&mut app, &mut frame, 560.0, vec![]);
    }

    #[test]
    fn session_rows_keep_their_height_and_their_buttons_work() {
        let ctx = egui::Context::default();
        let mut app = Gui::new(&eframe::CreationContext::_new_kittest(ctx.clone())).unwrap();
        app.last_refresh = Some(Instant::now());
        app.tailnet.lock().unwrap().port = Some(app.remote_port);
        for device in ["first", "second"] {
            let mut status = Status::default();
            interpret_session(
                &mut status,
                &format!(
                    "connected to {device} (linux) over LAN: 1920x1080 at 60 fps, game profile"
                ),
            );
            let id = app.next_session_id;
            app.next_session_id += 1;
            app.sessions.push(Session {
                id,
                device: device.into(),
                mode: "Game",
                proc: Proc {
                    child: None,
                    stdin: None,
                    status: Arc::new(Mutex::new(status)),
                    exited: Some("Ended".into()),
                    stopped: false,
                },
            });
        }
        let mut frame = eframe::Frame::_new_kittest();
        let mut render = |app: &mut Gui, events| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1380.0, 850.0),
                )),
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| eframe::App::ui(app, ui, &mut frame));
            output.textures_delta.clear();
            output
        };
        render(&mut app, vec![]);
        let output = render(&mut app, vec![]);
        assert!(output.shapes.iter().any(|shape| matches!(
            &shape.shape,
            egui::Shape::Text(t) if t.galley.job.text == "Local network"
        )));
        let buttons: Vec<_> = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(t) if t.galley.job.text == "Dismiss" => {
                    Some(t.pos + egui::vec2(3.0, 3.0))
                }
                _ => None,
            })
            .collect();
        assert_eq!(buttons.len(), 2);
        assert!(buttons[1].y - buttons[0].y >= 52.0, "rows overlap");
        for pressed in [true, false] {
            render(
                &mut app,
                vec![
                    egui::Event::PointerMoved(buttons[0]),
                    egui::Event::PointerButton {
                        pos: buttons[0],
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: Default::default(),
                    },
                ],
            );
        }
        assert_eq!(app.sessions.len(), 1);
        assert_eq!(app.sessions[0].device, "second");
    }

    #[test]
    fn remote_mode_is_saved_per_device_across_restarts() {
        #[derive(Default)]
        struct Storage(HashMap<String, String>);
        impl eframe::Storage for Storage {
            fn get_string(&self, key: &str) -> Option<String> {
                self.0.get(key).cloned()
            }
            fn set_string(&mut self, key: &str, value: String) {
                self.0.insert(key.into(), value);
            }
            fn remove_string(&mut self, key: &str) {
                self.0.remove(key);
            }
            fn flush(&mut self) {}
        }

        let ctx = egui::Context::default();
        let mut app = Gui::new(&eframe::CreationContext::_new_kittest(ctx.clone())).unwrap();
        assert_eq!(app.profile_for("room-pc"), Profile::Work);
        assert_eq!(app.profile_for("macbook"), Profile::Work);

        app.set_profile_for("Room-PC", Profile::Game);
        assert_eq!(app.profile_for("room-pc"), Profile::Game);
        assert_eq!(app.profile_for("macbook"), Profile::Work);

        let mut storage = Storage::default();
        eframe::App::save(&mut app, &mut storage);
        let mut cc = eframe::CreationContext::_new_kittest(egui::Context::default());
        cc.storage = Some(&storage);
        let restored = Gui::new(&cc).unwrap();
        assert_eq!(restored.profile_for("room-pc"), Profile::Game);
        assert_eq!(restored.profile_for("macbook"), Profile::Work);
        assert!(restored.game_fullscreen);
    }

    #[test]
    fn game_fullscreen_preference_persists_and_shapes_connect_args() {
        #[derive(Default)]
        struct Storage(HashMap<String, String>);
        impl eframe::Storage for Storage {
            fn get_string(&self, key: &str) -> Option<String> {
                self.0.get(key).cloned()
            }
            fn set_string(&mut self, key: &str, value: String) {
                self.0.insert(key.into(), value);
            }
            fn remove_string(&mut self, key: &str) {
                self.0.remove(key);
            }
            fn flush(&mut self) {}
        }

        let ctx = egui::Context::default();
        let mut app = Gui::new(&eframe::CreationContext::_new_kittest(ctx)).unwrap();
        assert!(app.game_fullscreen);

        // Work mode passes neither --fullscreen nor --windowed.
        let (work_profile, work_args) = app.connect_args("macbook".into());
        assert_eq!(work_profile, Profile::Work);
        assert!(
            !work_args
                .iter()
                .any(|a| a == "--fullscreen" || a == "--windowed")
        );

        // Game mode defaults to --fullscreen.
        app.set_profile_for("room-pc", Profile::Game);
        let (game_profile, game_args) = app.connect_args("room-pc".into());
        assert_eq!(game_profile, Profile::Game);
        assert!(game_args.iter().any(|a| a == "--fullscreen"));

        // Turning off Game fullscreen persists and passes --windowed.
        app.game_fullscreen = false;
        let (_, windowed_args) = app.connect_args("room-pc".into());
        assert!(windowed_args.iter().any(|a| a == "--windowed"));
        assert!(!windowed_args.iter().any(|a| a == "--fullscreen"));

        let mut storage = Storage::default();
        eframe::App::save(&mut app, &mut storage);
        let mut cc = eframe::CreationContext::_new_kittest(egui::Context::default());
        cc.storage = Some(&storage);
        let restored = Gui::new(&cc).unwrap();
        assert!(!restored.game_fullscreen);
    }

    #[test]
    fn route_survives_stream_stats() {
        let mut status = Status::default();
        interpret_session(
            &mut status,
            "connected to studio (linux) over LAN: 1920x1080 at 60 fps, game profile",
        );
        interpret_session(&mut status, "60 fps, 12 Mbit/s");
        assert_eq!(status.route, "LAN");
        assert_eq!(status.size, "1920 × 1080");
        assert_eq!(status.stats, "60 fps, 12 Mbit/s");
    }

    #[test]
    fn file_sends_show_route_and_folder() {
        let mut status = Status::default();
        interpret_session(
            &mut status,
            "sending to studio over LAN, which saves files in /home/me/Work, Notes",
        );
        assert_eq!(status.text, "Sending files");
        assert_eq!(status.route, "LAN");
        assert_eq!(status.stats, "to studio, into /home/me/Work, Notes");
    }

    #[test]
    fn folder_syncs_show_progress_and_outcome() {
        let mut status = Status::default();
        interpret_session(
            &mut status,
            "syncing /home/me/Photos to studio:/home/me/Downloads/Photos over Tailscale",
        );
        assert_eq!(status.text, "Syncing");
        assert_eq!(status.route, "Tailscale");
        assert_eq!(
            status.stats,
            "/home/me/Photos to studio:/home/me/Downloads/Photos"
        );
        interpret_session(&mut status, "synced 2026/beach.jpg (3.1 MB)");
        assert_eq!(status.files, "synced 2026/beach.jpg (3.1 MB)");
        interpret_session(&mut status, "in sync: copied 1 file (3.1 MB)");
        assert_eq!(status.text, "In sync");
    }

    #[test]
    fn get_transfer_builds_arguments_and_shows_progress() {
        let args = get_args(
            "studio",
            47820,
            Route::Lan,
            &["~/Docs/report.pdf".into(), "~/Photos".into()],
            Some("/home/me/Downloads"),
        );
        assert_eq!(
            args,
            [
                "get",
                "studio",
                "--port",
                "47820",
                "--via=lan",
                "--to=/home/me/Downloads",
                "--",
                "~/Docs/report.pdf",
                "~/Photos",
            ]
        );
        let mut status = Status::default();
        interpret_session(
            &mut status,
            "getting studio:~/Docs/report.pdf (2.0 MB) to /home/me/Downloads over LAN",
        );
        assert_eq!(status.text, "Getting files");
        assert_eq!(status.route, "LAN");
        interpret_session(&mut status, "received report.pdf (2.0 MB)");
        assert_eq!(status.files, "received report.pdf (2.0 MB)");
    }

    #[test]
    fn file_reconnect_clears_eta_without_losing_the_file_name() {
        for (verb, retry_verb, state) in [
            ("sending", "sending", "Sending files"),
            ("receiving", "getting", "Receiving files"),
        ] {
            let mut status = Status::default();
            interpret_session(&mut status, r#"transfer source "/home/me/clip.mov""#);
            interpret_session(
                &mut status,
                &format!("{verb} clip.mov: 40%, 400 B of 1000 B, 100 B/s, about 6 s left"),
            );
            interpret_session(
                &mut status,
                &format!(
                    "{retry_verb} clip.mov: the connection dropped (upload failed: timed out), reconnecting…"
                ),
            );
            let t = status.transfer.as_ref().unwrap();
            assert_eq!(status.text, "Reconnecting…");
            assert_eq!(t.file, "clip.mov");
            assert_eq!(t.source, "/home/me/clip.mov");
            assert_eq!(t.percent, Some(40));
            assert!(t.eta.is_empty());

            interpret_session(
                &mut status,
                &format!("{verb} clip.mov: 50%, 500 B of 1000 B, 100 B/s, about 5 s left"),
            );
            assert_eq!(status.text, state);
            assert_eq!(status.transfer.as_ref().unwrap().eta, "about 5 s left");
        }
    }

    #[test]
    fn folder_activity_keeps_the_current_file_separate_from_folder_eta() {
        let mut status = Status::default();
        interpret_session(&mut status, r#"transfer source "D:\\Footage""#);
        interpret_session(
            &mut status,
            "receiving Footage/: 40%, 400 B of 1000 B, 100 B/s, about 6 s left",
        );
        interpret_session(
            &mut status,
            r#"folder activity {"file":"RAW/clip.mov","done_files":1,"total_files":4}"#,
        );
        let transfer = status.transfer.as_ref().unwrap();
        assert_eq!(transfer.file, "Footage/");
        assert_eq!(transfer.eta, "about 6 s left");
        assert_eq!(
            transfer.active_path().as_deref(),
            Some(r"D:\Footage\RAW\clip.mov")
        );
        interpret_session(
            &mut status,
            r#"folder activity {"file":null,"done_files":4,"total_files":4}"#,
        );
        interpret_session(&mut status, "verifying Footage against destination…");
        assert_eq!(
            status.transfer.as_ref().unwrap().active_path().as_deref(),
            Some(r"D:\Footage")
        );
        interpret_session(&mut status, r#"transfer source "/home/me/Next""#);
        let transfer = status.transfer.as_ref().unwrap();
        assert!(transfer.folder_activity.is_none());
        assert!(transfer.eta.is_empty());
    }

    #[test]
    fn transfer_progress_lines_populate_direction_destination_and_eta() {
        let mut status = Status::default();
        interpret_session(
            &mut status,
            "sending to studio over LAN, which saves files in /home/me/Downloads",
        );
        interpret_session(&mut status, "sending archive.tar (1.0 GB)");
        interpret_session(
            &mut status,
            "sending archive.tar: 42%, 420 MB of 1.0 GB, 50 MB/s, about 12 s left",
        );
        let t = status.transfer.as_ref().expect("structured transfer");
        assert!(!t.pull);
        assert_eq!(t.remote, "studio");
        assert_eq!(t.destination, "/home/me/Downloads");
        assert_eq!(t.file, "archive.tar");
        assert_eq!(t.percent, Some(42));
        assert_eq!(t.progress, "420 MB of 1.0 GB · 50 MB/s");
        assert_eq!(t.eta, "about 12 s left");

        let mut pull = Status::default();
        interpret_session(
            &mut pull,
            "getting studio:~/Videos/clip.mp4 (2.0 GB) to /home/me/Downloads over Tailscale",
        );
        interpret_session(
            &mut pull,
            "receiving clip.mp4: 25%, 500 MB of 2.0 GB, 25 MB/s, about 1 min left",
        );
        let pt = pull.transfer.as_ref().expect("structured pull transfer");
        assert!(pt.pull);
        assert_eq!(pt.remote, "studio");
        assert_eq!(pt.destination, "/home/me/Downloads");
        assert_eq!(pt.file, "clip.mp4");
        assert_eq!(pt.percent, Some(25));
        assert_eq!(pt.eta, "about 1 min left");
    }

    #[test]
    fn folder_transfer_keeps_folder_progress_and_eta_across_synced_files() {
        let mut status = Status::default();
        interpret_session(&mut status, "sending folder Photos");
        let t = status.transfer.as_ref().expect("folder transfer");
        assert_eq!(t.file, "Photos/");
        assert_eq!(t.percent, Some(0));

        interpret_session(
            &mut status,
            "sending Photos/: 40%, 400 MB of 1.0 GB, 50 MB/s, about 12 s left",
        );
        // Individual files finishing must not clobber the folder progress bar or ETA.
        interpret_session(&mut status, "synced a/one.jpg (100 MB)");
        let t = status.transfer.as_ref().expect("folder transfer");
        assert_eq!(t.file, "Photos/");
        assert_eq!(t.percent, Some(40));
        assert_eq!(t.eta, "about 12 s left");

        interpret_session(
            &mut status,
            "sending Photos/: 100%, 1.0 GB of 1.0 GB, 50 MB/s",
        );
        let t = status.transfer.as_ref().expect("folder transfer");
        assert_eq!(t.file, "Photos/");
        assert_eq!(t.percent, Some(100));
        assert_eq!(t.eta, "");
    }

    #[test]
    fn foreground_host_tracks_incoming_and_outgoing_transfers_with_eta() {
        let mut status = Status::default();
        interpret_foreground_host(
            &mut status,
            "receiving movie.mkv from laptop into /Users/me/Downloads: 40%, 400 MB of 1.0 GB, 50 MB/s, about 12 s left",
        );
        assert_eq!(status.host_transfers.len(), 1);
        let t = &status.host_transfers[0];
        assert_eq!(t.direction, crate::transfer::Direction::Incoming);
        assert_eq!(t.peer, "laptop");
        assert_eq!(t.file, "movie.mkv");
        assert_eq!(t.folder, "/Users/me/Downloads");
        assert_eq!(t.done, 400 * 1024 * 1024);
        assert_eq!(t.total, 1024 * 1024 * 1024);
        assert_eq!(t.bytes_per_sec, 50 * 1024 * 1024);
        assert_eq!(t.eta_secs, Some(12));

        interpret_foreground_host(
            &mut status,
            "received movie.mkv (1.0 GB) from laptop in /Users/me/Downloads",
        );
        assert!(status.host_transfers.is_empty());

        interpret_foreground_host(
            &mut status,
            "sending backup.zip to laptop from /Users/me/Backups: 50%, 1.0 GB of 2.0 GB, 100 MB/s, about 10 s left",
        );
        assert_eq!(status.host_transfers.len(), 1);
        assert_eq!(
            status.host_transfers[0].direction,
            crate::transfer::Direction::Outgoing
        );
        assert_eq!(status.host_transfers[0].eta_secs, Some(10));

        interpret_foreground_host(
            &mut status,
            "could not send backup.zip to laptop: connection reset",
        );
        assert!(status.host_transfers.is_empty());

        interpret_foreground_host(
            &mut status,
            "sending backup.zip to laptop from /Users/me/Backups: 50%, 1.0 GB of 2.0 GB, 100 MB/s, about 10 s left",
        );
        interpret_foreground_host(&mut status, "sent backup.zip (2.0 GB) to laptop");
        assert!(status.host_transfers.is_empty());

        let prev_text = status.text.clone();
        interpret_foreground_host(
            &mut status,
            "host timing: 60 fps, convert p50 0.8/p95 1.2/max 1.5 ms, encode p50 3.1/p95 4.0/max 5.2 ms",
        );
        assert_eq!(status.text, prev_text);
    }

    #[test]
    fn remote_subfolder_joins_with_host_separator() {
        let folder = std::path::Path::new("/home/me/Photos");
        assert_eq!(crate::sync::remote_subfolder(folder, None), None);
        assert_eq!(
            crate::sync::remote_subfolder(folder, Some(r"C:\Users\me\")),
            Some(r"C:\Users\me\Photos".into())
        );
        assert_eq!(
            crate::sync::remote_subfolder(folder, Some("~/Backup")),
            Some("~/Backup/Photos".into())
        );
    }

    #[test]
    fn tracks_audio_and_mute() {
        let mut status = Status::default();
        interpret_session(
            &mut status,
            "connected to studio (linux) over LAN: 1920x1080 at 60 fps, game profile, \
             encoder x264enc, audio on, decoder avdec_h264",
        );
        assert!(status.audio && !status.muted);
        interpret_session(&mut status, "audio muted");
        assert!(status.muted);
        interpret_session(&mut status, "audio unmuted");
        assert!(!status.muted);
        interpret_session(&mut status, "no audio playback: no sink");
        assert!(!status.audio);
    }

    #[test]
    fn parses_log_lines() {
        assert_eq!(
            split_log_line("[2026-11-29T01:25:43Z INFO ] hello there"),
            ("INFO", "hello there")
        );
        assert_eq!(
            split_log_line("[2026-11-29T01:25:43Z ERROR] bad"),
            ("ERROR", "bad")
        );
        assert_eq!(split_log_line("plain"), ("", "plain"));
    }

    #[test]
    fn session_display_state_preserves_takeover_reason_and_late_errors() {
        let mut status = Status::default();
        interpret_session(&mut status, "session ended: macbook took over this desktop");
        let proc = Proc {
            child: None,
            stdin: None,
            status: Arc::new(Mutex::new(status.clone())),
            exited: Some("Ended".into()),
            stopped: false,
        };
        assert_eq!(
            proc.display_state(false, &status),
            "Ended: macbook took over this desktop"
        );

        // A late error parsed after `try_wait` cached "Stopped (1)" still wins.
        let late_error = Status {
            error: Some("the host refused: already in a session".into()),
            ..Default::default()
        };
        let proc = Proc {
            child: None,
            stdin: None,
            status: Arc::new(Mutex::new(late_error.clone())),
            exited: Some("Stopped (exit status: 1)".into()),
            stopped: false,
        };
        assert_eq!(
            proc.display_state(false, &late_error),
            "the host refused: already in a session"
        );

        // Manually stopping from the launcher still displays "Stopped".
        let proc = Proc {
            child: None,
            stdin: None,
            status: Arc::new(Mutex::new(status.clone())),
            exited: Some("Stopped".into()),
            stopped: true,
        };
        assert_eq!(proc.display_state(false, &status), "Stopped");
    }

    #[test]
    fn clicking_tailscale_chip_opens_tailscale_dialog() {
        let ctx = egui::Context::default();
        let mut app = Gui::new(&eframe::CreationContext::_new_kittest(ctx.clone())).unwrap();
        app.last_refresh = Some(Instant::now());
        {
            let mut tailnet = app.tailnet.lock().unwrap();
            tailnet.port = Some(app.remote_port);
            tailnet.me = Some(
                serde_json::from_value(serde_json::json!({
                    "HostName": "macbook",
                    "OS": "macOS",
                    "TailscaleIPs": ["100.64.0.30"]
                }))
                .unwrap(),
            );
            tailnet.shields_up = true;
        }
        let mut frame = eframe::Frame::_new_kittest();
        let mut render = |app: &mut Gui, events| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1380.0, 850.0),
                )),
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| eframe::App::ui(app, ui, &mut frame));
            output.textures_delta.clear();
            output
        };
        render(&mut app, vec![]);
        let output = render(&mut app, vec![]);
        let chip = output
            .shapes
            .iter()
            .find_map(|shape| match &shape.shape {
                egui::Shape::Text(t) if t.galley.job.text == "Incoming blocked" => {
                    Some(t.pos + egui::vec2(3.0, 3.0))
                }
                _ => None,
            })
            .expect("Tailscale chip should warn when Shields Up is on");
        for pressed in [true, false] {
            render(
                &mut app,
                vec![
                    egui::Event::PointerMoved(chip),
                    egui::Event::PointerButton {
                        pos: chip,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: Default::default(),
                    },
                ],
            );
        }
        render(&mut app, vec![]);
        let output = render(&mut app, vec![]);
        let texts: Vec<&str> = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(t) => Some(t.galley.job.text.as_str()),
                _ => None,
            })
            .collect();
        assert!(
            texts
                .iter()
                .any(|t| t.contains("Configure Tailscale on this computer")),
            "chip={chip:?}, texts={texts:?}"
        );
    }

    #[test]
    fn send_and_get_args_omit_limit_when_unlimited_and_include_when_set() {
        let paths = vec![PathBuf::from("/tmp/video.mp4")];
        let unlimited_send = send_args("room-pc", 9090, Route::Auto, &paths, None, None);
        assert!(!unlimited_send.iter().any(|a| a.starts_with("--limit")));

        let limited_send = send_args(
            "room-pc",
            9090,
            Route::Lan,
            &paths,
            Some(r"D:\Received"),
            Some(25.0),
        );
        assert!(limited_send.contains(&"--limit=25".to_string()));
        assert!(limited_send.contains(&r"--to=D:\Received".to_string()));

        let remote = vec!["~/renders/intro.mp4".to_string()];
        let unlimited_get = get_args_with_limit("room-pc", 9090, Route::Auto, &remote, None, None);
        assert!(!unlimited_get.iter().any(|a| a.starts_with("--limit")));

        let limited_get =
            get_args_with_limit("room-pc", 9090, Route::Auto, &remote, None, Some(12.5));
        assert!(limited_get.contains(&"--limit=12.5".to_string()));
    }

    #[test]
    fn selecting_device_exits_two_pane_browser() {
        let ctx = egui::Context::default();
        let mut app = Gui::new(&eframe::CreationContext::_new_kittest(ctx.clone())).unwrap();
        app.open_two_pane(&ctx, "room-pc".into());
        assert!(app.two_pane.is_some());
        app.select_device("macbook", false);
        assert!(app.two_pane.is_none());
        assert_eq!(app.selection.device, "macbook");
    }
}
