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

mod agents;
mod backups;
mod choose_monitor;
mod files;
mod hardware;
#[cfg(any(target_os = "linux", windows))]
mod internet_sharing;
mod phone;
mod power;
mod screen;
mod settings_page;
mod setup;
mod stopping;
mod tailscale;
mod task;
mod terminal;
mod theme;
mod tools;
mod transfers;
mod updates;
mod view;
mod widgets;

use stopping::STOPPING;

use crate::hosting;
use crate::lan::{Route, saved};
use crate::profile::{FpsPreference, Profile};
use crate::settings::{APP_ID, Settings};
use crate::tailnet::{self, Node};
use crate::{client, launcher, media, net, proto};

#[cfg(target_os = "linux")]
pub use setup::askpass;

const REFRESH_EVERY: Duration = Duration::from_secs(15);
/// Host status IPC while the launcher is open.
const HOST_POLL_EVERY: Duration = Duration::from_secs(2);
/// Settings / startup registration disk reads.
const SETTINGS_POLL_EVERY: Duration = Duration::from_secs(5);
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
const POWER_AGENT_RETRY_EVERY: Duration = Duration::from_secs(30);
/// UI floor when no child sessions or short-lived timers need a faster wake.
const IDLE_REPAINT_EVERY: Duration = Duration::from_secs(5);
const LOG_LINES: usize = 500;
const LOCAL_NETWORK_LABEL: &str = "Local network";
/// Fallback selection key when Tailscale has not reported this machine's name yet.
const THIS_COMPUTER: &str = "this computer";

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
#[cfg_attr(target_os = "macos", allow(dead_code))]
pub fn run(launch: Launch) -> Result<()> {
    check_display()?;
    open_window(Some(launch), None)
}

#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
fn ensure_power_agent_running() {
    std::thread::spawn(|| {
        let exe = hosting::binary_path()
            .ok()
            .filter(|p| p.is_file())
            .or_else(|| std::env::current_exe().ok());
        if let Some(exe) = exe
            && let Err(e) = crate::phone::start(&exe)
        {
            log::debug!("could not start background power service: {e:#}");
        }
    });
}

/// Opens the launcher. The caller holds the launcher lock.
pub fn open_launcher(signals: launcher::Signals) -> Result<()> {
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    {
        if Settings::read().is_ok_and(|settings| settings.power_agent) {
            ensure_power_agent_running();
        }
    }
    open_window(None, Some(signals))
}

/// Whether this user already has saved host settings or an installed copy of
/// Computer Link. Used only to decide whether to show the first-launch banner.
fn is_machine_configured() -> bool {
    if crate::settings::data_dir()
        .ok()
        .is_some_and(|d| d.join("host.json").is_file())
    {
        return true;
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    if hosting::binary_path().ok().is_some_and(|p| p.is_file()) {
        return true;
    }
    false
}

const DEFAULT_WINDOW_SIZE: [f32; 2] = [1380.0, 850.0];
const MIN_WINDOW_SIZE: [f32; 2] = [560.0, 420.0];

/// Ensure a persisted window size (for example one saved while minimized) never
/// opens smaller than the minimum size.
fn clamp_initial_viewport(mut vb: egui::ViewportBuilder) -> egui::ViewportBuilder {
    let min = vb
        .min_inner_size
        .unwrap_or(egui::Vec2::from(MIN_WINDOW_SIZE));
    let size = match vb.inner_size {
        Some(s) if s.x.is_finite() && s.y.is_finite() => s.max(min),
        _ => egui::Vec2::from(DEFAULT_WINDOW_SIZE).max(min),
    };
    vb = vb.with_inner_size(size).with_min_inner_size(min);
    vb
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
            .with_inner_size(DEFAULT_WINDOW_SIZE)
            .with_min_inner_size(MIN_WINDOW_SIZE)
            .with_drag_and_drop(true)
            .with_active(quiet.is_none()),
        persist_window: launch.is_none(),
        window_builder: Some(Box::new(clamp_initial_viewport)),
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
            let wake_ctx = cc.egui_ctx.clone();
            app.launcher = signals.map(|s| s.start_background(move || wake_ctx.request_repaint()));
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
    /// Monitors the host reported. Empty until a probe answers, or from a host
    /// that doesn't list them.
    displays: crate::proto::HostDisplays,
    /// Host can arrange display topology (Choose Monitor / CCD).
    choose_monitor: bool,
}

impl Device {
    fn state(&self, remote_port: u16, probe_port: Option<u16>) -> &AppState {
        if self.node.online && probe_port != Some(remote_port) {
            &AppState::Checking
        } else {
            &self.app
        }
    }

    fn from_node(node: Node) -> Self {
        Self {
            app: if node.online {
                AppState::Checking
            } else {
                AppState::Offline
            },
            node,
            lan: None,
            commit: None,
            can_update: false,
            displays: crate::proto::HostDisplays::default(),
            choose_monitor: false,
        }
    }
}

/// Puts this machine in the device list (READY / NOT HOSTING / …) like peers.
fn push_self_host(devices: &mut Vec<Device>, node: &Node) {
    if !node.can_host() {
        return;
    }
    let name = node.short_name();
    if name.is_empty() {
        return;
    }
    if devices
        .iter()
        .any(|device| device.node.short_name().eq_ignore_ascii_case(name))
    {
        return;
    }
    devices.push(Device::from_node(node.clone()));
}

#[derive(Default)]
struct Tailnet {
    me: Option<Node>,
    error: Option<String>,
    shields_up: bool,
    /// Shared with each frame's snapshot, so drawing doesn't copy the list.
    /// Changes go through `Arc::make_mut`.
    devices: Arc<Vec<Device>>,
    /// Saved LAN pairings by lowercased short host name -> whether local
    /// Wi-Fi without Tailscale is enabled.
    lan_pairings: Arc<HashMap<String, bool>>,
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
    label: String,
    /// Whether this child finishes cleanly when told `quit`.
    hears_quit: bool,
}

/// Only the desktop viewer reads its stdin (`client::read_commands`).
/// Transfers and `cl host` never do, so asking them to finish does nothing.
fn hears_quit(args: &[String]) -> bool {
    args.first().is_some_and(|command| command == "connect")
}

#[derive(Clone, Default, PartialEq)]
struct Status {
    /// The most relevant recent line, already interpreted for display.
    text: String,
    /// The latest stats line from a session.
    stats: String,
    /// Structured stream metrics for the launcher session row.
    stream_stats: Option<StreamStats>,
    /// `LAN` or `Tailscale`, once connected.
    route: String,
    /// The streamed desktop size, once connected.
    size: String,
    /// Whether Tailscale said it is relaying this session.
    relayed: bool,
    /// Whether the session plays the host's sound, and whether it is muted.
    audio: bool,
    muted: bool,
    microphone: Option<crate::events::Microphone>,
    /// The latest file transfer line.
    files: String,
    /// Structured transfer progress for `File transfer` and `Sync` sessions.
    transfer: Option<TransferStatus>,
    /// Live transfers reported by a foreground host (macOS).
    host_transfers: Vec<crate::transfer::ActiveTransfer>,
    error: Option<String>,
}

#[derive(Clone, Copy, PartialEq)]
pub(super) struct StreamStats {
    pub(super) fps: f64,
    pub(super) mbit_per_sec: f64,
    pub(super) rtt_ms: f64,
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
        foreground_host: bool,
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
        command.env(crate::events::ENV, "1");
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
                    if let Some(event) = crate::events::parse_line(&line) {
                        let changed = apply_event(&mut status.lock().unwrap(), event);
                        if changed {
                            ctx.request_repaint();
                        } else {
                            ctx.request_repaint_after(Duration::from_millis(100));
                        }
                        continue;
                    }
                    if crate::events::is_event_line(&line) {
                        continue;
                    }
                    let (level, msg) = split_log_line(&line);
                    push_log(&log, format!("{label}: {msg}"));
                    let changed =
                        apply_log_line(&mut status.lock().unwrap(), level, msg, foreground_host);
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
            label,
            hears_quit: hears_quit(args),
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

    /// Stops the process without waiting for it, as this runs on the window's
    /// thread. A viewer is asked to finish cleanly, so the other side hears
    /// goodbye, and forced after two seconds. Anything else is killed now.
    fn stop(&mut self) {
        let Some(mut child) = self.child.take() else {
            return;
        };
        self.stopped = true;
        self.exited.get_or_insert_with(|| "Stopped".into());
        let stdin = self.stdin.take();
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        if self.hears_quit
            && let Some(mut stdin) = stdin
        {
            let _ = stdin.write_all(b"quit\n");
            let _ = stdin.flush();
        }
        STOPPING.add(self.label.clone(), child, !self.hears_quit);
    }
}

impl Drop for Proc {
    fn drop(&mut self) {
        // Normally already stopped or ended. If not, the launcher is going
        // away unexpectedly and must not leave the child behind.
        let running = self.running();
        self.stop();
        if running {
            STOPPING.finish();
        }
    }
}

/// Folds one human log line from a child into its status. Only errors (and
/// non-timing status lines for a macOS foreground host) mutate `Status`; all
/// structured session, transfer, sync, and host-transfer state flows through
/// [`apply_event`].
fn apply_log_line(s: &mut Status, level: &str, msg: &str, foreground_host: bool) -> bool {
    let before = s.clone();
    if level == "ERROR" {
        s.error = Some(msg.to_string());
    }
    if foreground_host && !msg.starts_with(crate::telemetry::host::HostTimingSnapshot::LOG_PREFIX) {
        s.text = msg.to_owned();
    }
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

/// Folds one typed [`crate::events::ChildEvent`] into `Status`. Returns whether
/// the status shown changed.
fn apply_event(s: &mut Status, event: crate::events::ChildEvent) -> bool {
    use crate::events::ChildEvent;

    let before = s.clone();
    match event {
        ChildEvent::SessionConnected {
            route,
            width,
            height,
            audio,
            ..
        } => {
            s.text = "Connected".into();
            s.stats.clear();
            s.stream_stats = None;
            s.audio = audio;
            s.muted = false;
            s.route = route;
            s.size = format!("{width} × {height}");
        }
        ChildEvent::SessionStats {
            fps,
            mbit_per_sec,
            rtt_ms,
            summary,
        } => {
            s.stats = summary;
            s.stream_stats = Some(StreamStats {
                fps,
                mbit_per_sec,
                rtt_ms,
            });
        }
        ChildEvent::SessionMuted(muted) => {
            s.muted = muted;
        }
        ChildEvent::SessionMicrophone(state) => s.microphone = Some(state),
        ChildEvent::SessionAudioUnavailable => {
            s.audio = false;
        }
        ChildEvent::SessionReconnecting => {
            s.microphone = None;
            s.text = "Reconnecting…".into();
            s.stats.clear();
            s.stream_stats = None;
            // Keep `audio` so Mute stays beside Disconnect while the viewer
            // rebuilds the stream; SessionConnected refreshes it on resume.
        }
        ChildEvent::SessionRelayed => {
            s.relayed = true;
            s.text = "Connected through a Tailscale relay (slower, still encrypted)".into();
        }
        ChildEvent::SessionLanUnavailable => {
            s.text = "No shared LAN, trying Tailscale…".into();
        }
        ChildEvent::SessionEnded { reason } => {
            s.text = format!("Ended: {reason}");
        }
        ChildEvent::TransferSource { source } => {
            let t = s.transfer.get_or_insert_with(TransferStatus::default);
            t.source = source;
            t.folder_activity = None;
            t.percent = None;
            t.progress.clear();
            t.eta.clear();
        }
        ChildEvent::FolderActivity(activity) => {
            let t = s.transfer.get_or_insert_with(TransferStatus::default);
            t.folder_activity = Some(activity);
        }
        ChildEvent::TransferStarted {
            pull,
            remote,
            route,
            destination,
            file,
            is_folder,
            summary,
        } => {
            s.text = if pull {
                "Getting files"
            } else {
                "Sending files"
            }
            .into();
            s.route = route;
            s.stats = summary;
            let t = s.transfer.get_or_insert_with(TransferStatus::default);
            t.pull = pull;
            t.remote = remote;
            t.destination = destination;
            if let Some(file) = file {
                t.file = file;
            }
            if is_folder {
                t.percent = Some(0);
            }
        }
        ChildEvent::TransferFolderStarted { name } => {
            s.files = format!("sending folder {name}");
            let t = s.transfer.get_or_insert_with(TransferStatus::default);
            t.pull = false;
            t.file = if name.ends_with('/') {
                name
            } else {
                format!("{name}/")
            };
            t.percent = Some(0);
            t.progress.clear();
            t.eta.clear();
            if t.item_total.is_some() {
                t.item_index = Some(t.item_index.unwrap_or(0) + 1);
            }
        }
        ChildEvent::TransferItemStarted {
            pull,
            file,
            summary,
        } => {
            s.files = summary;
            let t = s.transfer.get_or_insert_with(TransferStatus::default);
            t.pull = pull;
            if t.item_total.is_some() {
                t.item_index = Some(t.item_index.unwrap_or(0) + 1);
            }
            t.file = file;
            t.percent = Some(0);
            t.progress.clear();
            t.eta.clear();
        }
        ChildEvent::TransferProgress {
            pull,
            file,
            percent,
            done_bytes,
            total_bytes,
            speed_bytes_per_sec,
            eta_secs,
            summary,
        } => {
            s.files = summary;
            s.text = if pull {
                "Receiving files"
            } else {
                "Sending files"
            }
            .into();
            let t = s.transfer.get_or_insert_with(TransferStatus::default);
            t.pull = pull;
            t.file = file;
            t.percent = Some(percent.min(100));
            t.progress = format_transfer_progress(done_bytes, total_bytes, speed_bytes_per_sec);
            t.eta = eta_secs
                .map(crate::transfer::format_eta)
                .unwrap_or_default();
        }
        ChildEvent::TransferResuming {
            pull,
            file,
            percent,
            done_bytes,
            total_bytes,
            summary,
        } => {
            s.files = summary;
            let t = s.transfer.get_or_insert_with(TransferStatus::default);
            t.pull = pull;
            t.file = file;
            t.percent = percent.map(|p| p.min(100));
            t.progress = format!(
                "resuming · {} of {}",
                crate::transfer::size(done_bytes),
                crate::transfer::size(total_bytes)
            );
            t.eta.clear();
        }
        ChildEvent::TransferVerifying { summary } => {
            s.files = summary;
            s.text = "Verifying…".into();
            if let Some(t) = &mut s.transfer {
                t.eta.clear();
            }
        }
        ChildEvent::TransferCompleted {
            file,
            skipped,
            summary,
        } => {
            s.files = summary;
            if let Some(t) = &mut s.transfer {
                t.percent = Some(100);
                t.eta.clear();
                let name = file
                    .filter(|f| !f.is_empty())
                    .unwrap_or_else(|| t.file.clone());
                if !name.is_empty() {
                    let list = if skipped {
                        &mut t.skipped_items
                    } else {
                        &mut t.completed_items
                    };
                    if !list.contains(&name) {
                        list.push(name);
                    }
                }
            }
        }
        ChildEvent::TransferFailed { summary } => {
            s.files = summary;
            if let Some(t) = &mut s.transfer {
                t.eta.clear();
            }
        }
        ChildEvent::TransferReconnecting => {
            if let Some(t) = &mut s.transfer {
                s.text = "Reconnecting…".into();
                t.eta.clear();
                if let Some(activity) = &mut t.folder_activity {
                    activity.file = None;
                }
            }
        }
        ChildEvent::SyncStarted {
            pull,
            remote,
            route,
            destination,
            summary,
        } => {
            s.text = "Syncing".into();
            s.route = route;
            s.stats = summary;
            let t = s.transfer.get_or_insert_with(TransferStatus::default);
            t.pull = pull;
            t.remote = remote;
            t.destination = destination;
        }
        ChildEvent::SyncStatus {
            in_sync,
            watching,
            summary,
        } => {
            if watching {
                s.text = "Watching for changes".into();
                if let Some(t) = &mut s.transfer {
                    t.eta.clear();
                }
            } else if in_sync {
                s.text = "In sync".into();
                s.files = summary;
                if let Some(t) = &mut s.transfer {
                    t.percent = Some(100);
                    t.eta.clear();
                }
            } else {
                s.text = "Some changes failed".into();
                s.files = summary;
                if let Some(t) = &mut s.transfer {
                    t.eta.clear();
                }
            }
        }
        ChildEvent::SyncActivity { summary } => {
            s.files = summary;
        }
        ChildEvent::HostTransferProgress {
            direction,
            peer,
            file,
            folder,
            done_bytes,
            total_bytes,
            speed_bytes_per_sec,
            eta_secs,
            ..
        } => {
            if let Some(existing) = s
                .host_transfers
                .iter_mut()
                .find(|t| t.direction == direction && t.peer == peer && t.file == file)
            {
                existing.done = done_bytes;
                existing.total = total_bytes;
                existing.bytes_per_sec = speed_bytes_per_sec;
                existing.eta_secs = eta_secs;
                existing.folder = folder;
            } else {
                let id = s.host_transfers.iter().map(|t| t.id).max().unwrap_or(0) + 1;
                s.host_transfers.push(crate::transfer::ActiveTransfer {
                    id,
                    direction,
                    peer,
                    file,
                    folder,
                    done: done_bytes,
                    total: total_bytes,
                    bytes_per_sec: speed_bytes_per_sec,
                    eta_secs,
                });
            }
        }
        ChildEvent::HostTransferEnded {
            direction,
            peer,
            file,
        } => {
            s.host_transfers
                .retain(|t| !(t.direction == direction && t.peer == peer && t.file == file));
        }
    }
    *s != before
}

fn remote_leaf(path: &str) -> &str {
    path.trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or(path)
}

fn format_transfer_progress(done_bytes: u64, total_bytes: u64, speed_bytes_per_sec: u64) -> String {
    let bytes = format!(
        "{} of {}",
        crate::transfer::size(done_bytes),
        crate::transfer::size(total_bytes)
    );
    if speed_bytes_per_sec > 0 {
        format!("{bytes} · {}/s", crate::transfer::size(speed_bytes_per_sec))
    } else {
        bytes
    }
}

struct RetrySend {
    target: String,
    label: String,
    paths: Vec<PathBuf>,
    replace: bool,
}

struct Session {
    id: u64,
    device: String,
    mode: &'static str,
    proc: Proc,
    retry_send: Option<RetrySend>,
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
#[derive(Clone, PartialEq)]
enum Pick {
    /// Where received files are saved on this computer.
    ReceivedFolder,
    /// One or more files to add to the Transfers tab selection.
    SendFiles,
    /// A folder to add to the Transfers tab selection.
    SendFolder,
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
    launcher: Option<launcher::SignalWatcher>,
    rt: tokio::runtime::Runtime,
    tailnet: Arc<Mutex<Tailnet>>,
    last_refresh: Option<Instant>,
    manual_target: bool,
    filter: String,
    settings_open: bool,
    settings_section: settings_page::SettingsSection,
    selection: Selection,
    view_only: bool,
    /// Whether Game mode sessions start in borderless fullscreen.
    game_fullscreen: bool,
    /// When sessions send Alt+Tab and the Windows key to the other computer.
    system_keys: client::SystemKeys,
    /// Contrast and color on this computer's viewer.
    picture: media::Picture,
    /// Per-device remote mode (`Work` or `Game`), keyed by lowercase device name.
    profiles: HashMap<String, Profile>,
    /// Per-device FPS preference (`Auto`, `60`, or `120`), keyed by lowercase device name.
    fps_prefs: HashMap<String, FpsPreference>,
    /// Per-device monitor name. Missing means the host's default capture.
    monitors: HashMap<String, String>,
    /// Per-device Screen card mode (`preview` or `choose-monitor`).
    screen_modes: HashMap<String, screen::ScreenMode>,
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
    /// Lazily populated via an isolated `probe-codecs` child process so the
    /// long-lived launcher never loads GStreamer into its own address space.
    capabilities: Option<Result<media::Capabilities>>,
    capabilities_job: task::BgTask<Result<media::Capabilities>>,
    capabilities_probed: bool,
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
    /// Which Transfers tab layout to render (`SelectionFirst` default, `Detailed` optional).
    transfers_layout: transfers::TransfersLayout,
    /// Staged files/folders for the selection-first Transfers tab.
    transfer_selection: transfers::TransferSelection,
    /// Open remote destination folder picker dialog, when active.
    remote_folder_picker: Option<transfers::RemoteFolderPicker>,
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    registration: String,
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    host_job: task::BgTask<Result<()>>,
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    host_poll: task::BgTask<(Result<hosting::State>, Vec<crate::transfer::ActiveTransfer>)>,
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    last_host_poll: Option<Instant>,
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    last_settings_poll: Option<Instant>,
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    last_power_agent_retry: Option<Instant>,
    trust_store: crate::trust::Store,
    /// Shown on a fresh, unconfigured launch until dismissed or configured.
    show_first_launch_banner: bool,
    first_launch_dismissed: bool,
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
    remote_host_job: Option<(String, bool, task::BgTask<Result<&'static str>>)>,
    /// A Disconnect request sent to a host: the device and its answer.
    end_session_job: Option<(String, task::BgTask<Result<bool>>)>,
    /// Enabling or disabling a saved local Wi-Fi (no Tailscale) pairing.
    lan_pair_job: Option<(String, Route, task::BgTask<Result<bool>>)>,
    /// Stop a process from the hardware Activity list.
    activity_stop: hardware::ActivityStop,
    fan_control: hardware::FanControlState,
    phone_panel: Option<phone::Panel>,
    /// The open native file dialog and what it is for.
    picking: Option<(Pick, task::BgTask<Vec<PathBuf>>)>,
    /// The Setup dialog and the `cl config` run it shows.
    setup: setup::Setup,
    show_setup: bool,
    /// Configure Tailscale through its CLI.
    tailscale: tailscale::Dialog,
    #[cfg(any(target_os = "linux", windows))]
    internet_sharing: internet_sharing::Sharing,
    /// `cl host`, where there is no background host to start.
    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    foreground_host: Option<Proc>,
    /// The selected device's screen, while it is hosting.
    preview: Option<screen::Preview>,
    /// Latest Choose Monitor topology state, and any in-flight request.
    display_topology: Option<crate::display_topology::DisplayState>,
    display_topology_for: String,
    display_topology_job: task::BgTask<anyhow::Result<crate::display_topology::DisplayState>>,
    /// The Screen card's Agents view.
    agents: agents::AgentsView,
    display_topology_error: Option<String>,
    /// Last Mode command submitted; suppresses combo re-fire until the job finishes.
    display_mode_inflight: Option<(String, u32, u32, u32, bool)>,
    /// When the shown topology state arrived, so a countdown runs on this
    /// computer's clock between polls.
    display_topology_at: Option<std::time::Instant>,
    /// When the last topology request finished, whether or not it worked.
    display_topology_checked: Option<std::time::Instant>,
    /// The in-flight topology request is a background countdown poll, which
    /// must not lock the controls.
    display_topology_polling: bool,
    /// This computer's own layout, kept briefly so painting does not open an X
    /// connection for every frame.
    local_displays: Option<(std::time::Instant, crate::proto::HostDisplays)>,
    /// Inline name for "Save current layout".
    save_preset_draft: String,
    show_save_preset: bool,
    /// Highlight layout numbers after Identify.
    identify_until: Option<std::time::Instant>,
    /// Live drag of a Choose Monitor panel (pointer-tracked, like Windows Settings).
    layout_drag: Option<crate::gui::choose_monitor::LayoutDrag>,
    load: Option<LoadWatch>,
    log: Log,
    show_log: bool,
    debug_logs: bool,
    save_preferences: bool,
    notice: Option<String>,
    /// "Check for updates" and the update it may be installing.
    tools: tools::Tools,
    updates: updates::Updates,
    remote_updates: Vec<updates::RemoteUpdate>,
    /// What the launcher watches to update by itself.
    update_watch: updates::Watch,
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
            rt: crate::compact_runtime(2)?,
            tailnet: Arc::default(),
            last_refresh: None,
            manual_target: false,
            filter: String::new(),
            settings_open: false,
            settings_section: settings_page::SettingsSection::default(),
            selection: Selection::default(),
            view_only: stored("view_only").as_deref() == Some("true"),
            game_fullscreen: stored("game_fullscreen").as_deref() != Some("false"),
            system_keys: stored("system_keys")
                .as_deref()
                .and_then(client::SystemKeys::from_arg)
                .unwrap_or_default(),
            picture: media::Picture {
                contrast: stored("picture_contrast").as_deref() != Some("false"),
                color: stored("picture_color").as_deref() != Some("false"),
                strength: stored("picture_strength")
                    .as_deref()
                    .and_then(media::PictureStrength::from_arg)
                    .unwrap_or_default(),
            },
            profiles: stored("profiles")
                .and_then(|json| serde_json::from_str(&json).ok())
                .unwrap_or_default(),
            fps_prefs: stored("fps_prefs")
                .and_then(|json| serde_json::from_str(&json).ok())
                .unwrap_or_default(),
            monitors: stored("monitors")
                .and_then(|json| serde_json::from_str(&json).ok())
                .unwrap_or_default(),
            screen_modes: stored("screen_modes")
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
            capabilities: media::Capabilities::read_cached().map(Ok),
            capabilities_job: task::BgTask::default(),
            capabilities_probed: false,
            decoder: stored("decoder").unwrap_or_default(),
            host: hosting::State::Stopped,
            host_transfers: Vec::new(),
            transfer_speed_limit_mbps: stored("transfer_speed_limit_mbps")
                .and_then(|v| v.parse::<f64>().ok())
                .filter(|v| v.is_finite() && *v > 0.0),
            speed_limit_input: String::new(),
            two_pane: None,
            folder_sync: files::FolderSyncState::default(),
            transfers_layout: stored("transfers_layout")
                .as_deref()
                .map(transfers::TransfersLayout::from_stored)
                .unwrap_or_default(),
            transfer_selection: transfers::TransferSelection::default(),
            remote_folder_picker: None,
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            registration: String::new(),
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            host_job: task::BgTask::default(),
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            host_poll: task::BgTask::default(),
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            last_host_poll: None,
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            last_settings_poll: None,
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            last_power_agent_retry: None,
            trust_store: crate::trust::read().unwrap_or_default(),
            show_first_launch_banner: stored("first_launch_dismissed").as_deref() != Some("true")
                && !is_machine_configured(),
            first_launch_dismissed: stored("first_launch_dismissed").as_deref() == Some("true"),
            sessions: Vec::new(),
            next_session_id: 1,
            terminal: terminal::Pane::new(
                stored("terminal_shown").as_deref() == Some("true"),
                stored("terminal_zoom").and_then(|z| z.parse().ok()),
                stored("terminal_users")
                    .and_then(|json| serde_json::from_str(&json).ok())
                    .unwrap_or_default(),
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
            lan_pair_job: None,
            activity_stop: hardware::ActivityStop::default(),
            fan_control: hardware::FanControlState::default(),
            phone_panel: None,
            picking: None,
            setup: setup::Setup::default(),
            show_setup: false,
            tailscale: tailscale::Dialog::default(),
            #[cfg(any(target_os = "linux", windows))]
            internet_sharing: internet_sharing::Sharing::default(),
            #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
            foreground_host: None,
            preview: None,
            display_topology: None,
            display_topology_for: String::new(),
            display_topology_job: task::BgTask::default(),
            agents: agents::AgentsView::default(),
            display_topology_error: None,
            display_mode_inflight: None,
            display_topology_at: None,
            display_topology_checked: None,
            display_topology_polling: false,
            local_displays: None,
            save_preset_draft: String::new(),
            show_save_preset: false,
            identify_until: None,
            layout_drag: None,
            load: None,
            log: Arc::default(),
            show_log: false,
            debug_logs: stored("debug_logs").as_deref() == Some("true"),
            save_preferences: true,
            notice,
            tools: tools::Tools::default(),
            updates: updates::Updates::default(),
            remote_updates: Vec::new(),
            update_watch: updates::Watch::default(),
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
        let force = {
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
            } else if !force {
                let inactive = ctx.input(|i| {
                    i.viewport().minimized == Some(true) || i.viewport().focused == Some(false)
                });
                let every = if inactive {
                    REFRESH_EVERY.saturating_mul(4)
                } else {
                    REFRESH_EVERY
                };
                if self.last_refresh.is_some_and(|t| t.elapsed() < every) {
                    return;
                }
            }
            s.refreshing = true;
            force
        };
        // Devices with a live outgoing desktop session from this launcher already
        // report Busy; skip re-probing them on periodic refresh.
        let mut live_desktop = Vec::new();
        if !force {
            for session in &mut self.sessions {
                if session.is_desktop() && session.proc.running() {
                    live_desktop.push(session.device.clone());
                }
            }
        }
        self.last_refresh = Some(Instant::now());
        self.rt.spawn(async move {
            let (me, mut devices, error) = match tailnet::status().await {
                Ok(status) => {
                    let mut devices: Vec<Device> = status
                        .hosts()
                        .map(|p| Device::from_node(p.clone()))
                        .collect();
                    // Self is not in hosts(); list it with peers so Choose Monitor
                    // uses the same Ready row as other computers.
                    if status.owns(&status.self_node) {
                        push_self_host(&mut devices, &status.self_node);
                    }
                    (Some(status.self_node.clone()), devices, None)
                }
                Err(e) => (None, Vec::new(), Some(format!("{e:#}"))),
            };
            let shields_up = if force {
                tailnet::prefs().await
            } else {
                tailnet::prefs_cached(Duration::from_secs(60)).await
            }
            .ok()
            .is_some_and(|p| p.shields_up);
            let all_saved = tokio::task::spawn_blocking(saved::all_saved_hosts)
                .await
                .unwrap_or_default();
            let lan_pairings: HashMap<String, bool> = all_saved
                .iter()
                .map(|h| (h.name.to_ascii_lowercase(), h.enabled))
                .collect();
            let saved: Vec<saved::SavedHost> =
                all_saved.into_iter().filter(|h| h.enabled).collect();
            for host in &saved {
                if !devices.iter().any(|d| d.node.matches_name(&host.name)) {
                    devices.push(Device::from_node(host.node()));
                }
            }
            {
                let previous_me = state.lock().unwrap().me.clone();
                if let Some(node) = me.as_ref().or(previous_me.as_ref()) {
                    push_self_host(&mut devices, node);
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
                        d.displays = old.displays.clone();
                        d.choose_monitor = old.choose_monitor;
                    }
                }
                if me.is_some() {
                    t.me = me;
                }
                t.error = error;
                t.shields_up = shields_up;
                t.lan_pairings = Arc::new(lan_pairings);
                t.devices = Arc::new(devices.clone());
            }
            ctx.request_repaint();

            let endpoint = net::client().ok();
            let probes: Vec<_> = devices
                .iter()
                .filter(|d| {
                    let name = d.node.short_name();
                    !live_desktop.iter().any(|live| live == name)
                })
                .map(|d| {
                    let name = d.node.short_name().to_string();
                    let tailnet = d.node.ipv4().filter(|_| d.node.online);
                    let endpoint = endpoint.clone();
                    let saved = saved.iter().find(|s| s.matches(&name)).cloned();
                    tokio::spawn(async move {
                        let (mut app, mut commit, can_update, mut displays, mut choose_monitor) =
                            match (tailnet, endpoint) {
                                (Some(ip), Some(endpoint)) => {
                                    let addr = SocketAddr::new(ip, port);
                                    let answer = tokio::time::timeout(
                                        Duration::from_secs(3),
                                        client::probe(&endpoint, addr, Some(&name)),
                                    )
                                    .await;
                                    hosting_state(answer, true)
                                }
                                (Some(_), None) => (AppState::NotHosting, None, false, None, None),
                                (None, _) => (AppState::Offline, None, false, None, None),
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
                            let (over_lan, lan_commit, _, lan_displays, lan_choose) =
                                hosting_state(answer, false);
                            if matches!(over_lan, AppState::Ready | AppState::Busy) {
                                (app, commit, displays, choose_monitor) =
                                    (over_lan, lan_commit, lan_displays, lan_choose);
                            }
                        }
                        (name, app, lan, commit, can_update, displays, choose_monitor)
                    })
                })
                .collect();
            for probe in probes {
                if let Ok((name, app, lan, commit, can_update, displays, choose_monitor)) =
                    probe.await
                {
                    if let Some(d) = Arc::make_mut(&mut state.lock().unwrap().devices)
                        .iter_mut()
                        .find(|d| d.node.short_name() == name)
                    {
                        d.app = app;
                        d.lan = lan;
                        d.commit = commit;
                        d.can_update = can_update;
                        // Soft failures leave displays/capability flags unset so
                        // the last good probe stays on screen for the Monitor menu.
                        if let Some(displays) = displays {
                            d.displays = displays;
                        }
                        if let Some(choose_monitor) = choose_monitor {
                            d.choose_monitor = choose_monitor;
                        }
                    }
                    ctx.request_repaint();
                }
            }
            finish(&state, &ctx, |_| {});
        });

        fn hosting_state(
            answer: Result<Result<client::Probed>, tokio::time::error::Elapsed>,
            tailnet: bool,
        ) -> (
            AppState,
            Option<String>,
            bool,
            Option<crate::proto::HostDisplays>,
            Option<bool>,
        ) {
            match answer {
                Ok(Ok(p)) if p.info.busy => (
                    AppState::Busy,
                    p.commit,
                    p.can_update,
                    Some(p.displays),
                    Some(p.choose_monitor),
                ),
                Ok(Ok(p)) => (
                    AppState::Ready,
                    p.commit,
                    p.can_update,
                    Some(p.displays),
                    Some(p.choose_monitor),
                ),
                Ok(Err(e)) if tailnet && e.to_string().contains("refused") => {
                    (AppState::Refused(format!("{e:#}")), None, false, None, None)
                }
                _ => (AppState::NotHosting, None, false, None, None),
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
            if edit.power_agent != previous.power_agent {
                settings.power_agent = edit.power_agent;
            }
            if edit.auto_update != previous.auto_update {
                settings.auto_update = edit.auto_update;
            }
            if edit.require_device_approval != previous.require_device_approval {
                settings.require_device_approval = edit.require_device_approval;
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
        self.host_job = task::BgTask::spawn(self.rt.handle(), ctx, action);
    }

    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    fn poll_host(&mut self, ctx: &egui::Context) {
        if self.host_job.is_running() {
            match self.host_job.poll_state() {
                task::PollState::Pending => return,
                task::PollState::Ready(Ok(())) => {
                    self.host_poll.clear();
                    self.last_host_poll = None;
                }
                task::PollState::Ready(Err(e)) => {
                    self.host_poll.clear();
                    self.notice = Some(format!("{e:#}"));
                    self.last_host_poll = None;
                }
                task::PollState::Closed => {
                    self.host_poll.clear();
                    self.notice = Some("host action ended unexpectedly".into());
                    self.last_host_poll = None;
                }
            }
        }
        if self.host_poll.is_running() {
            match self.host_poll.poll_state() {
                task::PollState::Pending => return,
                task::PollState::Ready((Ok(state), transfers)) => {
                    self.host = state;
                    self.host_transfers = transfers;
                }
                task::PollState::Ready((Err(e), _)) => {
                    self.host = hosting::State::Blocked(format!("{e:#}"));
                    self.host_transfers.clear();
                }
                task::PollState::Closed => {
                    self.host = hosting::State::Blocked("host poll ended unexpectedly".into());
                    self.host_transfers.clear();
                }
            }
        }
        let minimized = ctx.input(|i| i.viewport().minimized == Some(true));
        if minimized {
            return;
        }
        let focused = ctx.input(|i| i.viewport().focused != Some(false));
        let poll_every = if focused {
            HOST_POLL_EVERY
        } else {
            IDLE_REPAINT_EVERY
        };
        if self
            .last_host_poll
            .is_some_and(|t| t.elapsed() < poll_every)
        {
            return;
        }
        self.last_host_poll = Some(Instant::now());
        let prev_host = self.host.clone();
        let prev_transfers = self.host_transfers.clone();
        // The control poll runs outside the UI thread and only wakes egui when
        // host state or active transfers actually changed.
        self.host_poll = task::BgTask::spawn_if(
            self.rt.handle(),
            ctx,
            async move {
                let state = hosting::status().await;
                let transfers = if state.as_ref().is_ok_and(hosting::State::active) {
                    hosting::transfers().await.unwrap_or_default()
                } else {
                    Vec::new()
                };
                (state, transfers)
            },
            move |(state, transfers)| {
                let next_host = match state {
                    Ok(s) => s.clone(),
                    Err(e) => hosting::State::Blocked(format!("{e:#}")),
                };
                next_host != prev_host || *transfers != prev_transfers
            },
        );
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        {
            let settings_every = if focused {
                SETTINGS_POLL_EVERY
            } else {
                SETTINGS_POLL_EVERY.saturating_mul(4)
            };
            let refresh_settings = self
                .last_settings_poll
                .is_none_or(|t| t.elapsed() >= settings_every);
            if refresh_settings {
                self.last_settings_poll = Some(Instant::now());
                if let Ok(settings) = Settings::read_cached() {
                    self.settings.autostart = settings.autostart;
                    self.settings.power_agent = settings.power_agent;
                    self.settings.auto_update = settings.auto_update;
                    self.settings.require_device_approval = settings.require_device_approval;
                }
                self.registration = match hosting::startup_status(&self.settings) {
                    Ok(text) => text.into(),
                    Err(e) => e.to_string(),
                };
                self.refresh_trust_store();
                if self.show_first_launch_banner && is_machine_configured() {
                    self.show_first_launch_banner = false;
                }
                if self.settings.power_agent
                    && !crate::update::in_progress()
                    && self
                        .last_power_agent_retry
                        .is_none_or(|t| t.elapsed() >= POWER_AGENT_RETRY_EVERY)
                    && !hosting::power_agent_running().unwrap_or(true)
                {
                    self.last_power_agent_retry = Some(Instant::now());
                    ensure_power_agent_running();
                }
            }
        }
    }

    pub(super) fn refresh_trust_store(&mut self) {
        if let Ok(store) = crate::trust::read() {
            self.trust_store = store;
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
        let rx = task::BgTask::spawn(self.rt.handle(), ctx, async move {
            hosting::request_remote(&target, port, enable).await
        });
        self.remote_host_job = Some((device, enable, rx));
    }

    pub(super) fn poll_remote_hosting(&mut self, ctx: &egui::Context) {
        let Some((device, enable, rx)) = &mut self.remote_host_job else {
            return;
        };
        let state = rx.poll_state();
        if matches!(state, task::PollState::Pending) {
            return;
        }
        let device = device.clone();
        let enable = *enable;
        self.remote_host_job = None;
        match state {
            task::PollState::Ready(Ok(msg)) => {
                self.notice = None;
                push_log(&self.log, format!("{device}: {msg}"));
                self.refresh(ctx.clone(), true);
            }
            task::PollState::Ready(Err(e)) => {
                let verb = if enable { "start" } else { "stop" };
                let text = format!("Could not {verb} hosting on {device}: {e:#}");
                push_log(&self.log, text.clone());
                self.notice = Some(text);
            }
            task::PollState::Closed => {
                self.notice = Some("remote host request ended unexpectedly".into());
            }
            task::PollState::Pending => unreachable!(),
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
        let rx = task::BgTask::spawn(self.rt.handle(), ctx, async move {
            hosting::end_remote_session(&target, port).await
        });
        self.end_session_job = Some((device, rx));
    }

    pub(super) fn poll_end_session(&mut self, ctx: &egui::Context) {
        let Some((device, rx)) = &mut self.end_session_job else {
            return;
        };
        let result = match rx.poll_state() {
            task::PollState::Pending => return,
            task::PollState::Ready(result) => result,
            task::PollState::Closed => {
                Err(anyhow::anyhow!("disconnect request ended unexpectedly"))
            }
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

    pub(super) fn set_local_wifi(
        &mut self,
        ctx: &egui::Context,
        device: String,
        node: Option<Node>,
        enable: bool,
        previous_route: Route,
    ) {
        if self.lan_pair_job.is_some() {
            return;
        }
        let port = self.remote_port;
        let name = device.clone();
        let rx = task::BgTask::spawn(self.rt.handle(), ctx, async move {
            if enable {
                if let Some(ip) = node.as_ref().filter(|n| n.online).and_then(Node::ipv4) {
                    let endpoint = net::client()?;
                    let addr = SocketAddr::new(ip, port);
                    client::pair_and_save_lan(&endpoint, addr, node.as_ref(), false).await?;
                    let _ =
                        tokio::time::timeout(Duration::from_secs(1), endpoint.wait_idle()).await;
                    Ok(true)
                } else {
                    let found =
                        tokio::task::spawn_blocking(move || saved::set_enabled(&name, true))
                            .await
                            .context("updating local Wi-Fi setting panicked")??;
                    anyhow::ensure!(
                        found,
                        "connect via Tailscale first to enable local Wi-Fi without Tailscale"
                    );
                    Ok(true)
                }
            } else {
                tokio::task::spawn_blocking(move || saved::set_enabled(&name, false))
                    .await
                    .context("updating local Wi-Fi setting panicked")??;
                Ok(false)
            }
        });
        self.lan_pair_job = Some((device, previous_route, rx));
    }

    pub(super) fn poll_lan_pair(&mut self, ctx: &egui::Context) {
        let Some((device, previous_route, rx)) = &mut self.lan_pair_job else {
            return;
        };
        let result = match rx.poll_state() {
            task::PollState::Pending => return,
            task::PollState::Ready(result) => result,
            task::PollState::Closed => Err(anyhow::anyhow!(
                "local Wi-Fi pairing request ended unexpectedly"
            )),
        };
        let device = device.clone();
        let previous_route = *previous_route;
        self.lan_pair_job = None;
        match result {
            Ok(enabled) => {
                {
                    let mut t = self.tailnet.lock().unwrap();
                    Arc::make_mut(&mut t.lan_pairings).insert(device.to_ascii_lowercase(), enabled);
                }
                if enabled {
                    let _ = crate::routes::choose(&device, Route::LocalWifi);
                    if self.selection.device.eq_ignore_ascii_case(&device) {
                        self.route = Route::LocalWifi;
                    }
                }
                let text = if enabled {
                    format!("Local Wi-Fi without Tailscale enabled for {device}.")
                } else {
                    format!("Local Wi-Fi without Tailscale disabled for {device}.")
                };
                push_log(&self.log, text.clone());
                self.notice = Some(text);
                self.refresh(ctx.clone(), true);
            }
            Err(e) => {
                if self.selection.device.eq_ignore_ascii_case(&device)
                    && self.route == Route::LocalWifi
                {
                    self.route = previous_route;
                }
                let text = format!("Could not update local Wi-Fi for {device}: {e:#}");
                push_log(&self.log, text.clone());
                self.notice = Some(text);
            }
        }
    }

    pub(super) fn poll_activity(&mut self, _ctx: &egui::Context) {
        let result = match self.activity_stop.job.poll_state() {
            task::PollState::Pending => return,
            task::PollState::Ready(result) => result,
            task::PollState::Closed => Err(anyhow::anyhow!("the stop request ended unexpectedly")),
        };
        let name = self
            .activity_stop
            .ask
            .as_ref()
            .map(|(_, name)| name.clone())
            .unwrap_or_default();
        let device = self.activity_stop.device.clone();
        self.activity_stop.ask = None;
        match result {
            Ok(()) => {
                self.activity_stop.error = None;
                push_log(&self.log, format!("{device}: stopped {name}"));
            }
            Err(e) => {
                let text = format!("{e:#}");
                self.activity_stop.error = Some(text.clone());
                push_log(
                    &self.log,
                    format!("{device}: could not stop {name}: {text}"),
                );
            }
        }
    }

    pub(super) fn on_activity(
        &mut self,
        ctx: &egui::Context,
        device: &str,
        event: hardware::ActivityEvent,
    ) {
        if self.activity_stop.device != device {
            self.activity_stop = hardware::ActivityStop {
                device: device.to_owned(),
                ..hardware::ActivityStop::default()
            };
        }
        if self.activity_stop.job.is_running() {
            return;
        }
        match event {
            hardware::ActivityEvent::Ask { pid, name } => {
                self.activity_stop.ask = Some((pid, name));
                self.activity_stop.error = None;
            }
            hardware::ActivityEvent::Cancel => self.activity_stop.ask = None,
            hardware::ActivityEvent::Stop => {
                let Some((pid, name)) = self.activity_stop.ask.clone() else {
                    return;
                };
                let device = device.to_owned();
                let port = self.remote_port;
                let route = self.route;
                self.activity_stop.error = None;
                self.activity_stop.job = task::BgTask::spawn(self.rt.handle(), ctx, async move {
                    crate::activity::request(&device, port, route, pid, name).await
                });
            }
        }
    }

    pub(super) fn poll_fan_control(&mut self, _ctx: &egui::Context) {
        let result = match self.fan_control.job.poll_state() {
            task::PollState::Pending => return,
            task::PollState::Ready(result) => result,
            task::PollState::Closed => Err(anyhow::anyhow!(
                "the fan control request ended unexpectedly"
            )),
        };
        let device = self.fan_control.device.clone();
        self.fan_control.drafts.clear();
        match result {
            Ok(updated_fans) => {
                if let Some(load) = &self.load
                    && load.device == device
                {
                    load.watcher.update_fans(updated_fans);
                }
                self.fan_control.error = None;
                push_log(&self.log, format!("{device}: updated fan speed"));
            }
            Err(e) => {
                let text = format!("{e:#}");
                self.fan_control.error = Some(text.clone());
                push_log(
                    &self.log,
                    format!("{device}: could not change fan speed: {text}"),
                );
            }
        }
    }

    pub(super) fn on_fan_control(
        &mut self,
        ctx: &egui::Context,
        device: &str,
        ids: Vec<String>,
        target: crate::proto::FanTarget,
    ) {
        if self.fan_control.device != device {
            self.fan_control = hardware::FanControlState {
                device: device.to_owned(),
                ..hardware::FanControlState::default()
            };
        }
        if self.fan_control.job.is_running() {
            return;
        }
        let device = device.to_owned();
        let port = self.remote_port;
        let route = self.route_to(&device);
        self.fan_control.error = None;
        self.fan_control.job = task::BgTask::spawn(self.rt.handle(), ctx, async move {
            if ids.is_empty() {
                return crate::fans::request(&device, port, route, None, target).await;
            }
            let mut last = None;
            let mut first_err = None;
            for id in ids {
                match crate::fans::request(&device, port, route, Some(id), target).await {
                    Ok(fans) => last = Some(fans),
                    Err(err) => {
                        if first_err.is_none() {
                            first_err = Some(err);
                        }
                    }
                }
            }
            match last {
                Some(fans) => Ok(fans),
                None => Err(first_err.unwrap_or_else(|| anyhow::anyhow!("No fans updated"))),
            }
        });
    }

    fn connect_args(&self, target: String) -> (Profile, Vec<String>) {
        let profile = self.profile_for(&target);
        let fps = self.fps_for(&target);
        let via = format!("--via={}", self.route_to(&target).as_arg());
        let monitor = self.monitor_index(&target);
        let mut args = vec![
            "connect".to_string(),
            target,
            "--profile".into(),
            profile.as_arg().into(),
            "--fps".into(),
            fps.as_arg().into(),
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
        self.picture.append_args(&mut args);
        args.push(format!("--system-keys={}", self.system_keys.as_arg()));
        args.push(via);
        if let Some(index) = monitor {
            args.push(format!("--monitor={index}"));
        }
        (profile, args)
    }

    /// Tells every open desktop session to use the current picture settings.
    fn push_picture(&mut self) {
        let line = self.picture.command();
        for session in &mut self.sessions {
            if session.is_desktop() && session.proc.running() {
                session.proc.command(&line);
            }
        }
    }

    /// The saved monitor name for `device`, if the user picked one.
    fn monitor_for(&self, device: &str) -> Option<String> {
        let key = device.trim().to_ascii_lowercase();
        self.monitors.get(&key).cloned()
    }

    fn set_monitor_for(&mut self, device: &str, name: Option<String>) {
        let key = device.trim().to_ascii_lowercase();
        if key.is_empty() {
            return;
        }
        match name.filter(|name| !name.is_empty()) {
            Some(name) => {
                self.monitors.insert(key, name);
            }
            None => {
                self.monitors.remove(&key);
            }
        }
    }

    /// Screen card mode for `device` (Preview by default).
    fn screen_mode_for(&self, device: &str) -> screen::ScreenMode {
        let key = device.trim().to_ascii_lowercase();
        self.screen_modes
            .get(&key)
            .copied()
            .unwrap_or(screen::ScreenMode::Preview)
    }

    fn set_screen_mode_for(&mut self, device: &str, mode: screen::ScreenMode) {
        let key = device.trim().to_ascii_lowercase();
        if key.is_empty() {
            return;
        }
        if mode == screen::ScreenMode::Preview {
            self.screen_modes.remove(&key);
        } else {
            self.screen_modes.insert(key, mode);
        }
    }

    /// The host's index for the monitor saved for `device`, when that monitor
    /// is in the latest probe.
    fn monitor_index(&self, device: &str) -> Option<u32> {
        let saved = self.monitor_for(device)?;
        let tailnet = self.tailnet.lock().unwrap();
        let found = tailnet
            .devices
            .iter()
            .find(|candidate| candidate.node.matches_name(device))?;
        found
            .displays
            .screens
            .iter()
            .find(|screen| screen.name == saved)
            .map(|screen| screen.index)
    }

    fn connect(&mut self, ctx: &egui::Context, target: String, label: String) {
        let (profile, args) = self.connect_args(target);
        self.open_process(&args, label, profile.label(), None, ctx);
    }

    /// Active file transfers currently running on this computer's host.
    /// Also records incoming transfers that just finished so the receiver UI
    /// can show verified files with an Open action.
    fn active_host_transfers(&mut self) -> Vec<crate::transfer::ActiveTransfer> {
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        {
            self.host_transfers.clone()
        }
        #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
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

    /// Sends `paths` to `target` into `dest` without overwriting existing
    /// files (the host creates numbered copies when a name already exists).
    pub(super) fn send_paths(
        &mut self,
        ctx: &egui::Context,
        target: String,
        label: String,
        paths: Vec<PathBuf>,
        dest: Option<String>,
    ) -> bool {
        self.send_paths_with_options(ctx, target, label, paths, dest, false)
    }

    /// Whether the selection-first Transfers tab is currently showing in the main workspace.
    pub(super) fn is_transfers_tab_active(&self) -> bool {
        !self.settings_open
            && self.two_pane.is_none()
            && self.transfers_layout == transfers::TransfersLayout::SelectionFirst
            && self.screen_mode_for(&self.selection.device) == screen::ScreenMode::Transfers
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

    /// Returns the custom remote send destination folder saved for `device`, if any.
    pub(super) fn send_folder_for(&self, device: &str) -> Option<&str> {
        if device.is_empty() {
            return None;
        }
        self.send_folders
            .get(device)
            .or_else(|| {
                self.send_folders
                    .iter()
                    .find(|(k, _)| k.eq_ignore_ascii_case(device))
                    .map(|(_, v)| v)
            })
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
    }

    /// Sets or clears the custom remote send destination folder for `device`.
    pub(super) fn set_send_folder_for(&mut self, device: &str, folder: Option<String>) {
        if device.is_empty() {
            return;
        }
        self.send_folders
            .retain(|k, _| !k.eq_ignore_ascii_case(device));
        if let Some(folder) = folder
            .map(|f| f.trim().to_owned())
            .filter(|f| !f.is_empty())
        {
            self.send_folders.insert(device.to_owned(), folder);
        }
    }

    /// Re-sends a failed or stopped outgoing file transfer using the device's
    /// current send destination folder and removes the old row on success.
    pub(super) fn retry_transfer_session(&mut self, ctx: &egui::Context, index: usize) {
        let Some(retry) = self
            .sessions
            .get_mut(index)
            .and_then(|s| s.retry_send.take())
        else {
            return;
        };
        let dest = self.send_folder_for(&retry.target).map(str::to_owned);
        if self.send_paths_with_options(
            ctx,
            retry.target.clone(),
            retry.label.clone(),
            retry.paths.clone(),
            dest,
            retry.replace,
        ) {
            self.sessions.remove(index);
        } else if let Some(session) = self.sessions.get_mut(index) {
            session.retry_send = Some(retry);
        }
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
        let started = self.open_process(
            &args,
            label.clone(),
            "File transfer",
            Some(TransferStatus {
                remote: target.clone(),
                destination: dest.unwrap_or_else(|| "received-files folder".into()),
                file: first_file,
                items,
                item_total: (item_total > 1).then_some(item_total),
                ..TransferStatus::default()
            }),
            ctx,
        );
        if started && let Some(session) = self.sessions.last_mut() {
            session.retry_send = Some(RetrySend {
                target,
                label,
                paths,
                replace,
            });
        }
        started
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
                destination: to.unwrap_or_else(local_receive_label),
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
            self.notice =
                Some("Computer Link was updated. Click Restart to update, then try again.".into());
            return false;
        }
        if hears_quit(args) {
            STOPPING.kill(&label);
        }
        match Proc::spawn(
            args,
            label.clone(),
            self.debug_logs,
            self.log.clone(),
            ctx.clone(),
            false,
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
                    retry_send: None,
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

/// Where a download with no chosen folder is saved, so the queue can open it.
/// Falls back to a short label when that folder can't be resolved.
fn local_receive_label() -> String {
    receive_folder_label(crate::transfer::folder().ok().as_deref())
}

fn receive_folder_label(folder: Option<&std::path::Path>) -> String {
    folder
        .map(|dir| dir.display().to_string())
        .filter(|dir| !dir.is_empty())
        .unwrap_or_else(|| "received-files folder".into())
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
    mbps.to_string()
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
                    .map(launcher::SignalWatcher::agree_to_close);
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
        // `SignalWatcher` wakes egui from its background thread only when a
        // focus/restart request arrives; only keep a periodic backup wake when
        // scheduled backups actually exist.
        if !self.backups.list.is_empty() || self.backups.running().is_some() {
            ctx.request_repaint_after(IDLE_REPAINT_EVERY);
        }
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
        storage.set_string("system_keys", self.system_keys.as_arg().into());
        storage.set_string("picture_contrast", self.picture.contrast.to_string());
        storage.set_string("picture_color", self.picture.color.to_string());
        storage.set_string("picture_strength", self.picture.strength.as_arg().into());
        storage.set_string("profile", self.default_profile.as_arg().into());
        if let Ok(json) = serde_json::to_string(&self.profiles) {
            storage.set_string("profiles", json);
        }
        if let Ok(json) = serde_json::to_string(&self.fps_prefs) {
            storage.set_string("fps_prefs", json);
        }
        if let Ok(json) = serde_json::to_string(&self.monitors) {
            storage.set_string("monitors", json);
        }
        if let Ok(json) = serde_json::to_string(&self.screen_modes) {
            storage.set_string("screen_modes", json);
        }
        storage.set_string("route", self.route.as_arg().into());
        storage.set_string("remote_port", self.remote_port.to_string());
        storage.set_string("decoder", self.decoder.clone());
        storage.set_string("debug_logs", self.debug_logs.to_string());
        storage.set_string(
            "first_launch_dismissed",
            self.first_launch_dismissed.to_string(),
        );
        storage.set_string("terminal_shown", self.terminal.open.to_string());
        storage.set_string("terminal_zoom", self.terminal.zoom.to_string());
        if let Ok(json) = serde_json::to_string(&self.terminal.users) {
            storage.set_string("terminal_users", json);
        }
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
        storage.set_string(
            "transfers_layout",
            self.transfers_layout.as_stored().to_owned(),
        );
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.refresh(ctx.clone(), false);
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        self.poll_host(&ctx);
        self.poll_updates(&ctx);
        self.poll_remote_updates();
        self.poll_capabilities();
        self.follow_route();
        self.take_picked(&ctx);
        // Child sessions and short-lived dialogs request faster wakes themselves;
        // keep a slower floor so an idle launcher does not paint at 1 Hz forever.
        ctx.request_repaint_after(self.idle_repaint_after(&ctx));
        self.show(ui, frame);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        for s in &mut self.sessions {
            s.proc.stop();
        }
        #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
        if let Some(host) = &mut self.foreground_host {
            host.stop();
        }
        // They all finish at the same time, and none may outlive this window.
        STOPPING.finish();
    }
}

impl Gui {
    /// Polls any in-flight `probe-codecs` child process without starting one.
    pub(super) fn poll_capabilities(&mut self) {
        if !self.capabilities_job.is_running() {
            return;
        }
        match self.capabilities_job.poll_state() {
            task::PollState::Pending => {}
            task::PollState::Ready(result) => {
                self.capabilities = Some(result);
            }
            task::PollState::Closed => {
                if self.capabilities.is_none() {
                    self.capabilities =
                        Some(Err(anyhow::anyhow!("codec probe ended unexpectedly")));
                }
            }
        }
    }

    /// Triggers a one-shot background `probe-codecs` run once per launcher
    /// session when codec UI (Settings or Advanced) is actually opened.
    pub(super) fn ensure_capabilities(&mut self, ctx: &egui::Context) {
        self.poll_capabilities();
        if self.capabilities_probed || self.capabilities_job.is_running() {
            return;
        }
        self.capabilities_probed = true;
        self.capabilities_job = task::BgTask::spawn(self.rt.handle(), ctx, async {
            tokio::task::spawn_blocking(media::Capabilities::detect_isolated)
                .await
                .unwrap_or_else(|e| Err(anyhow::anyhow!("codec probe failed: {e}")))
        });
    }

    /// Baseline UI wake cadence. Dialogs and jobs that need a faster tick call
    /// `request_repaint_after` themselves; this only raises the idle floor.
    fn idle_repaint_after(&mut self, ctx: &egui::Context) -> Duration {
        for session in &mut self.sessions {
            if session.proc.running() {
                return Duration::from_secs(1);
            }
        }
        let (minimized, focused) = ctx.input(|i| {
            (
                i.viewport().minimized == Some(true),
                i.viewport().focused != Some(false),
            )
        });
        if minimized {
            Duration::from_secs(60)
        } else if !focused {
            IDLE_REPAINT_EVERY.saturating_mul(3)
        } else {
            IDLE_REPAINT_EVERY
        }
    }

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

    /// The saved FPS preference for `device`, defaulting to Auto.
    fn fps_for(&self, device: &str) -> FpsPreference {
        let key = device.trim().to_ascii_lowercase();
        if key.is_empty() {
            return FpsPreference::Auto;
        }
        self.fps_prefs
            .get(&key)
            .copied()
            .unwrap_or(FpsPreference::Auto)
    }

    fn set_fps_for(&mut self, device: &str, fps: FpsPreference) {
        let key = device.trim().to_ascii_lowercase();
        if key.is_empty() {
            return;
        }
        if fps == FpsPreference::Auto {
            self.fps_prefs.remove(&key);
        } else {
            self.fps_prefs.insert(key, fps);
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
        let what_dialog = what.clone();
        let picked = task::BgTask::spawn(self.rt.handle(), ctx, async move {
            let dialog = rfd::AsyncFileDialog::new();
            let chosen: Vec<_> = match what_dialog {
                Pick::ReceivedFolder => dialog
                    .set_title("Folder for received files")
                    .pick_folder()
                    .await
                    .into_iter()
                    .collect(),
                Pick::SendFiles => dialog
                    .set_title("Select files to send")
                    .pick_files()
                    .await
                    .unwrap_or_default(),
                Pick::SendFolder => dialog
                    .set_title("Select folder to send")
                    .pick_folder()
                    .await
                    .into_iter()
                    .collect(),
            };
            chosen.iter().map(|f| f.path().to_path_buf()).collect()
        });
        self.picking = Some((what, picked));
    }

    /// Takes what the file dialog chose, once it closes.
    fn take_picked(&mut self, ctx: &egui::Context) {
        let Some((_, picked)) = &mut self.picking else {
            return;
        };
        let paths = match picked.poll_state() {
            task::PollState::Pending => return,
            task::PollState::Ready(paths) => paths,
            task::PollState::Closed => Vec::new(),
        };
        let Some((what, _)) = self.picking.take() else {
            return;
        };
        match what {
            Pick::ReceivedFolder => {
                if let Some(path) = paths.into_iter().next() {
                    self.set_received(Some(path));
                }
            }
            Pick::SendFiles | Pick::SendFolder => {
                if !paths.is_empty() {
                    if self.transfers_layout == transfers::TransfersLayout::Detailed
                        && !self.selection.device.is_empty()
                    {
                        let target = self.selection.device.clone();
                        let dest = self.send_folder_for(&target).map(str::to_owned);
                        self.send_paths(ctx, target.clone(), target, paths, dest);
                    } else {
                        self.transfer_selection
                            .add_paths(paths, self.rt.handle(), ctx);
                    }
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

    /// Whether this computer is currently hosting.
    pub(super) fn is_hosting(&mut self) -> bool {
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        {
            self.host.active()
        }
        #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
        {
            self.foreground_host.as_mut().is_some_and(Proc::running) || self.host.active()
        }
    }

    /// Where there is no always-on supervisor, `cl host` runs either while this
    /// window is open or as a background host started remotely.
    #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
    fn foreground_host_controls(&mut self, ui: &mut egui::Ui) {
        use egui::RichText;
        let fg_running = self.foreground_host.as_mut().is_some_and(Proc::running);
        let bg_running = self.host.active();
        let running = fg_running || bg_running;
        #[cfg(target_os = "macos")]
        let changing = self.host_job.is_running();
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
                self.notice = Some(
                    "Computer Link was updated. Click Restart to update before hosting.".into(),
                );
            } else {
                let spawned = Proc::spawn(
                    &["host".to_owned()],
                    "host".to_owned(),
                    self.debug_logs,
                    self.log.clone(),
                    ui.ctx().clone(),
                    true,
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

    /// Tailscale short name for this machine, or [`THIS_COMPUTER`] when unknown.
    fn local_device_name(&self) -> String {
        let name = {
            let tailnet = self.tailnet.lock().unwrap();
            tailnet
                .me
                .as_ref()
                .map(|node| node.short_name().to_owned())
                .filter(|name| !name.is_empty())
        };
        name.unwrap_or_else(|| THIS_COMPUTER.to_owned())
    }

    /// Selects this machine like a Ready-list row (does not force Choose Monitor).
    fn select_local_device(&mut self) {
        let name = self.local_device_name();
        self.select_device(&name, false);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Not a test: the child that `start_child` runs. It reports on stderr
    /// and, like a viewer, says goodbye when told to quit unless `deaf`.
    fn act_as_child(deaf: bool) {
        if std::env::var_os(crate::events::ENV).is_none() {
            return;
        }
        eprintln!("[0 ERROR] ready");
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).unwrap();
        if deaf {
            std::thread::sleep(Duration::from_secs(60));
        }
        eprintln!("[0 ERROR] heard {}", line.trim());
    }

    #[test]
    #[ignore = "run as a child by the stop tests"]
    fn child_that_hears_quit() {
        act_as_child(false);
    }

    #[test]
    #[ignore = "run as a child by the stop tests"]
    fn child_that_ignores_quit() {
        act_as_child(true);
    }

    fn wait_for_line(child: &Proc, line: &str) {
        let deadline = Instant::now() + Duration::from_secs(30);
        while child.status().error.as_deref() != Some(line) {
            assert!(Instant::now() < deadline, "the child never said {line}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Starts this test program as `command`, which it takes for a filter.
    fn start_child(command: &str, act: &str, label: &str) -> Proc {
        let act = format!("gui::tests::{act}");
        let args = [command, "--exact", &act, "--ignored", "--nocapture"];
        let child = Proc::spawn(
            &args.map(str::to_owned),
            label.into(),
            false,
            Log::default(),
            egui::Context::default(),
            false,
            Status::default(),
        )
        .unwrap();
        wait_for_line(&child, "ready");
        child
    }

    #[test]
    fn stopping_a_viewer_lets_it_say_goodbye() {
        let mut viewer = start_child("connect", "child_that_hears_quit", "polite");
        viewer.stop();
        assert!(!viewer.running());
        wait_for_line(&viewer, "heard quit");
        STOPPING.finish();
        assert!(STOPPING.forced("polite").is_empty());
    }

    #[test]
    fn stopping_viewers_that_ignore_quit_does_not_wait_for_them() {
        let mut viewers: Vec<_> = (0..3)
            .map(|_| start_child("connect", "child_that_ignores_quit", "stuck"))
            .collect();
        viewers.iter_mut().for_each(Proc::stop);
        // All are still running, with their goodbye time counting down at once.
        assert_eq!(STOPPING.forced("stuck"), [false; 3]);
        assert!(viewers.iter_mut().all(|viewer| !viewer.running()));
        // Dismissing the rows leaves them to finish, and closing waits for all.
        drop(viewers);
        assert_eq!(STOPPING.forced("stuck"), [false; 3]);
        STOPPING.finish();
        assert!(STOPPING.forced("stuck").is_empty());
    }

    #[test]
    fn stopping_a_transfer_kills_it_at_once() {
        for command in ["send", "get", "host"] {
            let mut transfer = start_child(command, "child_that_hears_quit", command);
            transfer.stop();
            assert!(STOPPING.forced(command).iter().all(|&forced| forced));
            STOPPING.finish();
            assert!(STOPPING.forced(command).is_empty());
            assert_eq!(transfer.status().error.as_deref(), Some("ready"));
        }
    }

    #[test]
    fn a_new_viewer_forces_only_the_old_one_for_the_same_device() {
        let mut old = start_child("connect", "child_that_ignores_quit", "again");
        let mut other = start_child("connect", "child_that_ignores_quit", "elsewhere");
        old.stop();
        other.stop();
        STOPPING.kill("again");
        assert!(STOPPING.forced("again").iter().all(|&forced| forced));
        assert_eq!(STOPPING.forced("elsewhere"), [false]);
        STOPPING.finish();
    }

    #[test]
    fn stopping_a_child_that_ended_leaves_nothing_to_wait_for() {
        let mut child = start_child("connect", "child_that_hears_quit", "ended");
        child.command("bye");
        child.child.as_mut().unwrap().wait().unwrap();
        child.stop();
        assert!(STOPPING.forced("ended").is_empty());
    }

    #[test]
    fn dropping_a_running_child_waits_until_it_is_gone() {
        drop(start_child("connect", "child_that_ignores_quit", "dropped"));
        assert!(STOPPING.forced("dropped").is_empty());
    }

    #[test]
    fn push_self_host_lists_this_machine_once() {
        let node: Node = serde_json::from_value(serde_json::json!({
            "HostName": "room-pc",
            "OS": "linux",
            "Online": true,
        }))
        .unwrap();
        let mut devices = Vec::new();
        push_self_host(&mut devices, &node);
        push_self_host(&mut devices, &node);
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].node.short_name(), "room-pc");
        assert!(matches!(devices[0].app, AppState::Checking));
    }

    #[test]
    fn push_self_host_skips_phones() {
        let phone: Node = serde_json::from_value(serde_json::json!({
            "HostName": "pixel",
            "OS": "android",
            "Online": true,
        }))
        .unwrap();
        let mut devices = Vec::new();
        push_self_host(&mut devices, &phone);
        assert!(devices.is_empty());
    }

    #[test]
    fn terminal_button_opens_over_the_workspace_and_keeps_the_dashboard() {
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
        {
            let mut tailnet = app.tailnet.lock().unwrap();
            tailnet.port = Some(app.remote_port);
            tailnet.devices = vec![Device {
                node: serde_json::from_value(serde_json::json!({
                    "HostName": "room-pc",
                    "OS": "linux",
                    "Online": true,
                    "TailscaleIPs": ["100.64.0.20"]
                }))
                .unwrap(),
                app: AppState::Ready,
                lan: None,
                commit: None,
                can_update: false,
                displays: crate::proto::HostDisplays::default(),
                choose_monitor: false,
            }]
            .into();
        }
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
        let find =
            |output: &egui::FullOutput, label: &str, in_header: bool| -> Option<egui::Pos2> {
                output.shapes.iter().find_map(|shape| match &shape.shape {
                    egui::Shape::Text(t)
                        if t.galley.job.text == label && (t.pos.y < 48.0) == in_header =>
                    {
                        Some(t.pos + t.galley.size() / 2.0)
                    }
                    _ => None,
                })
            };
        let click = |app: &mut Gui, frame: &mut eframe::Frame, width, label: &str| {
            let output = render(app, frame, width, vec![]);
            let button = find(&output, label, false).unwrap_or_else(|| panic!("missing {label}"));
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

        app.selection.device = "room-pc".into();
        let output = render(&mut app, &mut frame, 1600.0, vec![]);
        assert!(find(&output, "Terminal", true).is_none());
        let hardware = find(&output, "Hardware", false).expect("hardware dashboard");
        let terminal = find(&output, "Terminal", false).expect("Terminal button");
        // Prefer the connection-row Files button above Screen.
        let transfers = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(t) if t.galley.job.text == "Files" && t.pos.y >= 48.0 => {
                    Some(t.pos + t.galley.size() / 2.0)
                }
                _ => None,
            })
            .min_by(|a, b| {
                let da = (a.y - terminal.y).abs() + (a.x - terminal.x).abs() * 0.25;
                let db = (b.y - terminal.y).abs() + (b.x - terminal.x).abs() * 0.25;
                da.partial_cmp(&db).unwrap_or(std::cmp::Ordering::Equal)
            })
            .expect("Files button");
        let screen = find(&output, "Screen", false).expect("Screen card");
        assert!(
            hardware.x > 900.0,
            "hardware dashboard should be on the right"
        );
        assert!(
            hardware.x > screen.x,
            "hardware dashboard should sit to the right of the screen"
        );
        assert!(
            transfers.x < terminal.x && (transfers.y - terminal.y).abs() < 24.0,
            "Terminal should sit beside File transfers"
        );
        assert!(
            transfers.y < screen.y,
            "file transfers should sit in the connection card above Screen"
        );
        assert!(!restored_visibility(&mut app));
        click(&mut app, &mut frame, 1600.0, "Terminal");
        assert!(app.terminal.open);
        let output = render(&mut app, &mut frame, 1600.0, vec![]);
        assert!(find(&output, "Screen", false).is_none());
        let title = find(&output, "Terminal", false).expect("terminal title");
        let hardware = find(&output, "Hardware", false).expect("hardware dashboard");
        assert!(title.x < hardware.x, "terminal opens in the workspace");
        assert!(hardware.x > 900.0);
        assert!(restored_visibility(&mut app));
        click(&mut app, &mut frame, 1600.0, "Close");
        assert!(!app.terminal.open);
        assert!(!restored_visibility(&mut app));

        // Sidebar folds under 820; hardware must not reappear just because the
        // central column alone is still ≥ 660.
        let output = render(&mut app, &mut frame, 780.0, vec![]);
        assert!(
            find(&output, "Hardware", false).is_none(),
            "hardware column stays hidden while the device sidebar is folded"
        );
        assert!(find(&output, "Device", false).is_some());

        let output = render(&mut app, &mut frame, 560.0, vec![]);
        assert!(find(&output, "Hardware", false).is_none());
        assert!(find(&output, "Terminal", false).unwrap().x < 560.0);
        // Ready selection makes the connection card tall; the Screen card still
        // shows its mode control below it.
        assert!(find(&output, "Preview", false).is_some());
        click(&mut app, &mut frame, 560.0, "Terminal");
        let output = render(&mut app, &mut frame, 560.0, vec![]);
        assert!(find(&output, "Preview", false).is_none());
        assert!(find(&output, "Terminal", false).is_some());
        click(&mut app, &mut frame, 560.0, "Close");
        let output = render(&mut app, &mut frame, 560.0, vec![]);
        assert!(find(&output, "Preview", false).is_some());
        assert!(!restored_visibility(&mut app));
    }

    #[test]
    fn only_lines_that_change_the_status_count_as_changes() {
        use crate::events::ChildEvent;

        let mut status = Status::default();
        let stats = ChildEvent::SessionStats {
            fps: 60.0,
            mbit_per_sec: 12.0,
            rtt_ms: 4.0,
            summary: "60 fps, 12 Mbit/s, round trip 4.0 ms".into(),
        };
        assert!(apply_event(&mut status, stats.clone()));
        assert!(!apply_event(&mut status, stats));
        assert!(!apply_log_line(
            &mut status,
            "DEBUG",
            "video bitrate now 30000 kbit/s",
            false
        ));
        assert!(apply_log_line(
            &mut status,
            "ERROR",
            "decoder failed",
            false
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
                    displays: crate::proto::HostDisplays::default(),
                    choose_monitor: false,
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
            apply_event(
                &mut status,
                crate::events::ChildEvent::SessionConnected {
                    host: device.into(),
                    route: "LAN".into(),
                    width: 1920,
                    height: 1080,
                    fps: 60,
                    audio: false,
                },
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
                    label: device.into(),
                    hears_quit: true,
                },
                retry_send: None,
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
        assert!(
            buttons.iter().all(|pos| pos.x < 292.0),
            "sessions stay in the left column: {buttons:?}"
        );
        assert!(
            buttons[0].y < 420.0,
            "sessions stay above the screen: {buttons:?}"
        );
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
    fn fps_preference_is_saved_per_device_and_passed_to_connect() {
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
        assert_eq!(app.fps_for("room-pc"), FpsPreference::Auto);
        app.set_fps_for("Room-PC", FpsPreference::Fps60);
        assert_eq!(app.fps_for("room-pc"), FpsPreference::Fps60);
        assert_eq!(app.fps_for("macbook"), FpsPreference::Auto);

        let (_, args) = app.connect_args("room-pc".into());
        assert!(
            args.iter()
                .zip(args.iter().skip(1))
                .any(|(flag, value)| { flag == "--fps" && value == "60" })
        );

        let mut storage = Storage::default();
        eframe::App::save(&mut app, &mut storage);
        let mut cc = eframe::CreationContext::_new_kittest(egui::Context::default());
        cc.storage = Some(&storage);
        let restored = Gui::new(&cc).unwrap();
        assert_eq!(restored.fps_for("room-pc"), FpsPreference::Fps60);
        assert_eq!(restored.fps_for("macbook"), FpsPreference::Auto);
    }

    #[test]
    fn monitor_choice_is_saved_per_device_and_passed_to_connect() {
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
        assert!(app.monitor_for("room-pc").is_none());
        let (_, args) = app.connect_args("room-pc".into());
        assert!(!args.iter().any(|arg| arg.starts_with("--monitor")));

        app.set_monitor_for("Room-PC", Some("HDMI-0".into()));
        assert_eq!(app.monitor_for("room-pc").as_deref(), Some("HDMI-0"));
        assert!(app.monitor_for("macbook").is_none());
        // The name isn't a monitor the host has reported, so connect omits it.
        let (_, args) = app.connect_args("room-pc".into());
        assert!(!args.iter().any(|arg| arg.starts_with("--monitor")));

        app.tailnet.lock().unwrap().devices = Arc::new(vec![Device {
            node: serde_json::from_value(serde_json::json!({"HostName":"room-pc","OS":"linux"}))
                .unwrap(),
            app: AppState::Ready,
            lan: None,
            commit: None,
            can_update: false,
            displays: crate::proto::HostDisplays {
                whole: true,
                screens: vec![
                    crate::proto::HostDisplay {
                        index: 0,
                        name: "DP-1".into(),
                        x: 0,
                        y: 0,
                        width: 1920,
                        height: 1080,
                        primary: true,
                    },
                    crate::proto::HostDisplay {
                        index: 1,
                        name: "HDMI-0".into(),
                        x: 1920,
                        y: 0,
                        width: 1920,
                        height: 1080,
                        primary: false,
                    },
                ],
            },
            choose_monitor: false,
        }]);
        let (_, args) = app.connect_args("room-pc".into());
        assert!(args.iter().any(|arg| arg == "--monitor=1"));

        app.set_monitor_for("room-pc", None);
        let (_, args) = app.connect_args("room-pc".into());
        assert!(!args.iter().any(|arg| arg.starts_with("--monitor")));

        app.set_monitor_for("room-pc", Some("HDMI-0".into()));
        let mut storage = Storage::default();
        eframe::App::save(&mut app, &mut storage);
        let mut cc = eframe::CreationContext::_new_kittest(egui::Context::default());
        cc.storage = Some(&storage);
        let restored = Gui::new(&cc).unwrap();
        assert_eq!(restored.monitor_for("room-pc").as_deref(), Some("HDMI-0"));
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
    fn system_keys_preference_persists_and_shapes_connect_args() {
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
        assert_eq!(app.system_keys, client::SystemKeys::Fullscreen);
        let (_, args) = app.connect_args("room-pc".into());
        assert!(args.iter().any(|a| a == "--system-keys=fullscreen"));

        app.system_keys = client::SystemKeys::Always;
        let (_, args) = app.connect_args("room-pc".into());
        assert!(args.iter().any(|a| a == "--system-keys=always"));

        let mut storage = Storage::default();
        eframe::App::save(&mut app, &mut storage);
        let mut cc = eframe::CreationContext::_new_kittest(egui::Context::default());
        cc.storage = Some(&storage);
        let restored = Gui::new(&cc).unwrap();
        assert_eq!(restored.system_keys, client::SystemKeys::Always);
    }

    #[test]
    fn picture_preference_persists_and_shapes_connect_args() {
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
        assert_eq!(app.picture, media::Picture::default());
        let (_, args) = app.connect_args("room-pc".into());
        assert!(!args.iter().any(|arg| {
            arg == "--no-contrast" || arg == "--no-color" || arg.starts_with("--picture")
        }));

        app.picture.contrast = false;
        app.picture.strength = media::PictureStrength::Strong;
        let (_, args) = app.connect_args("room-pc".into());
        assert!(args.iter().any(|arg| arg == "--no-contrast"));
        assert!(args.iter().any(|arg| arg == "--picture=strong"));
        assert!(!args.iter().any(|arg| arg == "--no-color"));
        assert_eq!(
            app.picture.command(),
            "picture contrast=off color=on strength=strong"
        );

        let mut storage = Storage::default();
        eframe::App::save(&mut app, &mut storage);
        let mut cc = eframe::CreationContext::_new_kittest(egui::Context::default());
        cc.storage = Some(&storage);
        let restored = Gui::new(&cc).unwrap();
        assert_eq!(restored.picture, app.picture);
    }

    fn deliver_event(status: &mut Status, event: crate::events::ChildEvent) {
        let line = crate::events::format_line(&event).expect("event serializes");
        let parsed = crate::events::parse_line(&line).expect("event parses");
        apply_event(status, parsed);
    }

    #[test]
    fn route_survives_stream_stats() {
        use crate::events::ChildEvent;

        let mut status = Status::default();
        deliver_event(
            &mut status,
            ChildEvent::SessionConnected {
                host: "studio".into(),
                route: "LAN".into(),
                width: 1920,
                height: 1080,
                fps: 60,
                audio: false,
            },
        );
        deliver_event(
            &mut status,
            ChildEvent::SessionStats {
                fps: 60.0,
                mbit_per_sec: 12.0,
                rtt_ms: 4.5,
                summary: "60 fps, 12.0 Mbit/s, round trip 4.5 ms".into(),
            },
        );
        assert_eq!(status.route, "LAN");
        assert_eq!(status.size, "1920 × 1080");
        assert_eq!(status.stats, "60 fps, 12.0 Mbit/s, round trip 4.5 ms");
        let metrics = status.stream_stats.expect("structured stream metrics");
        assert_eq!(metrics.fps, 60.0);
        assert_eq!(metrics.mbit_per_sec, 12.0);
        assert_eq!(metrics.rtt_ms, 4.5);
    }

    #[test]
    fn file_sends_show_route_and_folder() {
        use crate::events::ChildEvent;

        let mut status = Status::default();
        deliver_event(
            &mut status,
            ChildEvent::TransferStarted {
                pull: false,
                remote: "studio".into(),
                route: "LAN".into(),
                destination: "/home/me/Work, Notes".into(),
                file: None,
                is_folder: false,
                summary: "to studio, into /home/me/Work, Notes".into(),
            },
        );
        assert_eq!(status.text, "Sending files");
        assert_eq!(status.route, "LAN");
        assert_eq!(status.stats, "to studio, into /home/me/Work, Notes");
    }

    #[test]
    fn folder_syncs_show_progress_and_outcome() {
        use crate::events::ChildEvent;

        let mut status = Status::default();
        deliver_event(
            &mut status,
            ChildEvent::SyncStarted {
                pull: false,
                remote: "studio".into(),
                route: "Tailscale".into(),
                destination: "/home/me/Downloads/Photos".into(),
                summary: "/home/me/Photos to studio:/home/me/Downloads/Photos".into(),
            },
        );
        assert_eq!(status.text, "Syncing");
        assert_eq!(status.route, "Tailscale");
        assert_eq!(
            status.stats,
            "/home/me/Photos to studio:/home/me/Downloads/Photos"
        );
        deliver_event(
            &mut status,
            ChildEvent::SyncActivity {
                summary: "synced 2026/beach.jpg (3.1 MB)".into(),
            },
        );
        assert_eq!(status.files, "synced 2026/beach.jpg (3.1 MB)");
        deliver_event(
            &mut status,
            ChildEvent::SyncStatus {
                in_sync: true,
                watching: false,
                summary: "in sync: copied 1 file (3.1 MB)".into(),
            },
        );
        assert_eq!(status.text, "In sync");
    }

    #[test]
    fn get_transfer_builds_arguments_and_shows_progress() {
        use crate::events::ChildEvent;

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
        deliver_event(
            &mut status,
            ChildEvent::TransferStarted {
                pull: true,
                remote: "studio".into(),
                route: "LAN".into(),
                destination: "/home/me/Downloads".into(),
                file: Some("report.pdf".into()),
                is_folder: false,
                summary: "studio:~/Docs/report.pdf (2.0 MB) to /home/me/Downloads".into(),
            },
        );
        assert_eq!(status.text, "Getting files");
        assert_eq!(status.route, "LAN");
        deliver_event(
            &mut status,
            ChildEvent::TransferCompleted {
                file: Some("report.pdf".into()),
                skipped: false,
                summary: "received report.pdf (2.0 MB)".into(),
            },
        );
        assert_eq!(status.files, "received report.pdf (2.0 MB)");
    }

    #[test]
    fn file_reconnect_clears_eta_without_losing_the_file_name() {
        use crate::events::ChildEvent;

        for (pull, state) in [(false, "Sending files"), (true, "Receiving files")] {
            let mut status = Status::default();
            deliver_event(
                &mut status,
                ChildEvent::TransferSource {
                    source: "/home/me/clip.mov".into(),
                },
            );
            deliver_event(
                &mut status,
                ChildEvent::TransferProgress {
                    pull,
                    file: "clip.mov".into(),
                    percent: 40,
                    done_bytes: 400,
                    total_bytes: 1000,
                    speed_bytes_per_sec: 100,
                    eta_secs: Some(6),
                    summary: "clip.mov: 40%".into(),
                },
            );
            deliver_event(&mut status, ChildEvent::TransferReconnecting);
            let t = status.transfer.as_ref().unwrap();
            assert_eq!(status.text, "Reconnecting…");
            assert_eq!(t.file, "clip.mov");
            assert_eq!(t.source, "/home/me/clip.mov");
            assert_eq!(t.percent, Some(40));
            assert!(t.eta.is_empty());

            deliver_event(
                &mut status,
                ChildEvent::TransferProgress {
                    pull,
                    file: "clip.mov".into(),
                    percent: 50,
                    done_bytes: 500,
                    total_bytes: 1000,
                    speed_bytes_per_sec: 100,
                    eta_secs: Some(5),
                    summary: "clip.mov: 50%".into(),
                },
            );
            assert_eq!(status.text, state);
            assert_eq!(status.transfer.as_ref().unwrap().eta, "about 5 s left");
        }
    }

    #[test]
    fn folder_activity_keeps_the_current_file_separate_from_folder_eta() {
        use crate::events::ChildEvent;

        let mut status = Status::default();
        deliver_event(
            &mut status,
            ChildEvent::TransferSource {
                source: r"D:\Footage".into(),
            },
        );
        deliver_event(
            &mut status,
            ChildEvent::TransferProgress {
                pull: true,
                file: "Footage/".into(),
                percent: 40,
                done_bytes: 400,
                total_bytes: 1000,
                speed_bytes_per_sec: 100,
                eta_secs: Some(6),
                summary: "receiving Footage/: 40%".into(),
            },
        );
        deliver_event(
            &mut status,
            ChildEvent::FolderActivity(crate::transfer::FolderActivity {
                file: Some("RAW/clip.mov".into()),
                done_files: 1,
                total_files: 4,
            }),
        );
        let transfer = status.transfer.as_ref().unwrap();
        assert_eq!(transfer.file, "Footage/");
        assert_eq!(transfer.eta, "about 6 s left");
        assert_eq!(
            transfer.active_path().as_deref(),
            Some(r"D:\Footage\RAW\clip.mov")
        );
        deliver_event(
            &mut status,
            ChildEvent::FolderActivity(crate::transfer::FolderActivity {
                file: None,
                done_files: 4,
                total_files: 4,
            }),
        );
        deliver_event(
            &mut status,
            ChildEvent::TransferVerifying {
                summary: "verifying Footage against destination…".into(),
            },
        );
        assert_eq!(
            status.transfer.as_ref().unwrap().active_path().as_deref(),
            Some(r"D:\Footage")
        );
        deliver_event(
            &mut status,
            ChildEvent::TransferSource {
                source: "/home/me/Next".into(),
            },
        );
        let transfer = status.transfer.as_ref().unwrap();
        assert!(transfer.folder_activity.is_none());
        assert!(transfer.eta.is_empty());
    }

    #[test]
    fn transfer_progress_lines_populate_direction_destination_and_eta() {
        use crate::events::ChildEvent;

        let mut status = Status::default();
        deliver_event(
            &mut status,
            ChildEvent::TransferStarted {
                pull: false,
                remote: "studio".into(),
                route: "LAN".into(),
                destination: "/home/me/Downloads".into(),
                file: None,
                is_folder: false,
                summary: "to studio, into /home/me/Downloads".into(),
            },
        );
        deliver_event(
            &mut status,
            ChildEvent::TransferItemStarted {
                pull: false,
                file: "archive.tar".into(),
                summary: "sending archive.tar (1.0 GB)".into(),
            },
        );
        deliver_event(
            &mut status,
            ChildEvent::TransferProgress {
                pull: false,
                file: "archive.tar".into(),
                percent: 42,
                done_bytes: 420 * 1024 * 1024,
                total_bytes: 1024 * 1024 * 1024,
                speed_bytes_per_sec: 50 * 1024 * 1024,
                eta_secs: Some(12),
                summary: "sending archive.tar: 42%".into(),
            },
        );
        let t = status.transfer.as_ref().expect("structured transfer");
        assert!(!t.pull);
        assert_eq!(t.remote, "studio");
        assert_eq!(t.destination, "/home/me/Downloads");
        assert_eq!(t.file, "archive.tar");
        assert_eq!(t.percent, Some(42));
        assert_eq!(t.progress, "420.0 MB of 1.0 GB · 50.0 MB/s");
        assert_eq!(t.eta, "about 12 s left");

        let mut pull = Status::default();
        deliver_event(
            &mut pull,
            ChildEvent::TransferStarted {
                pull: true,
                remote: "studio".into(),
                route: "Tailscale".into(),
                destination: "/home/me/Downloads".into(),
                file: Some("clip.mp4".into()),
                is_folder: false,
                summary: "studio:~/Videos/clip.mp4 (2.0 GB) to /home/me/Downloads".into(),
            },
        );
        deliver_event(
            &mut pull,
            ChildEvent::TransferProgress {
                pull: true,
                file: "clip.mp4".into(),
                percent: 25,
                done_bytes: 500 * 1024 * 1024,
                total_bytes: 2 * 1024 * 1024 * 1024,
                speed_bytes_per_sec: 25 * 1024 * 1024,
                eta_secs: Some(60),
                summary: "receiving clip.mp4: 25%".into(),
            },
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
        use crate::events::ChildEvent;

        let mut status = Status::default();
        deliver_event(
            &mut status,
            ChildEvent::TransferFolderStarted {
                name: "Photos".into(),
            },
        );
        let t = status.transfer.as_ref().expect("folder transfer");
        assert_eq!(t.file, "Photos/");
        assert_eq!(t.percent, Some(0));

        deliver_event(
            &mut status,
            ChildEvent::TransferProgress {
                pull: false,
                file: "Photos/".into(),
                percent: 40,
                done_bytes: 400 * 1024 * 1024,
                total_bytes: 1024 * 1024 * 1024,
                speed_bytes_per_sec: 50 * 1024 * 1024,
                eta_secs: Some(12),
                summary: "sending Photos/: 40%".into(),
            },
        );
        // Individual files finishing must not clobber the folder progress bar or ETA.
        deliver_event(
            &mut status,
            ChildEvent::SyncActivity {
                summary: "synced a/one.jpg (100 MB)".into(),
            },
        );
        let t = status.transfer.as_ref().expect("folder transfer");
        assert_eq!(t.file, "Photos/");
        assert_eq!(t.percent, Some(40));
        assert_eq!(t.eta, "about 12 s left");

        deliver_event(
            &mut status,
            ChildEvent::TransferProgress {
                pull: false,
                file: "Photos/".into(),
                percent: 100,
                done_bytes: 1024 * 1024 * 1024,
                total_bytes: 1024 * 1024 * 1024,
                speed_bytes_per_sec: 50 * 1024 * 1024,
                eta_secs: None,
                summary: "sending Photos/: 100%".into(),
            },
        );
        let t = status.transfer.as_ref().expect("folder transfer");
        assert_eq!(t.file, "Photos/");
        assert_eq!(t.percent, Some(100));
        assert_eq!(t.eta, "");
    }

    #[test]
    fn foreground_host_tracks_incoming_and_outgoing_transfers_with_eta() {
        use crate::events::ChildEvent;

        let mut status = Status::default();
        deliver_event(
            &mut status,
            ChildEvent::HostTransferProgress {
                direction: crate::transfer::Direction::Incoming,
                peer: "laptop".into(),
                file: "movie.mkv".into(),
                folder: "/Users/me/Downloads".into(),
                percent: 40,
                done_bytes: 400 * 1024 * 1024,
                total_bytes: 1024 * 1024 * 1024,
                speed_bytes_per_sec: 50 * 1024 * 1024,
                eta_secs: Some(12),
            },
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

        deliver_event(
            &mut status,
            ChildEvent::HostTransferEnded {
                direction: crate::transfer::Direction::Incoming,
                peer: "laptop".into(),
                file: "movie.mkv".into(),
            },
        );
        assert!(status.host_transfers.is_empty());

        deliver_event(
            &mut status,
            ChildEvent::HostTransferProgress {
                direction: crate::transfer::Direction::Outgoing,
                peer: "laptop".into(),
                file: "backup.zip".into(),
                folder: "/Users/me/Backups".into(),
                percent: 50,
                done_bytes: 1024 * 1024 * 1024,
                total_bytes: 2 * 1024 * 1024 * 1024,
                speed_bytes_per_sec: 100 * 1024 * 1024,
                eta_secs: Some(10),
            },
        );
        assert_eq!(status.host_transfers.len(), 1);
        assert_eq!(
            status.host_transfers[0].direction,
            crate::transfer::Direction::Outgoing
        );
        assert_eq!(status.host_transfers[0].eta_secs, Some(10));

        deliver_event(
            &mut status,
            ChildEvent::HostTransferEnded {
                direction: crate::transfer::Direction::Outgoing,
                peer: "laptop".into(),
                file: "backup.zip".into(),
            },
        );
        assert!(status.host_transfers.is_empty());

        let prev_text = status.text.clone();
        apply_log_line(
            &mut status,
            "INFO",
            "host timing: 60 fps, convert p50 0.8/p95 1.2/max 1.5 ms, encode p50 3.1/p95 4.0/max 5.2 ms",
            true,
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
        use crate::events::ChildEvent;

        let mut status = Status::default();
        deliver_event(
            &mut status,
            ChildEvent::SessionConnected {
                host: "studio".into(),
                route: "LAN".into(),
                width: 1920,
                height: 1080,
                fps: 60,
                audio: true,
            },
        );
        assert!(status.audio && !status.muted);
        use crate::events::Microphone;
        assert_eq!(status.microphone, None);
        deliver_event(&mut status, ChildEvent::SessionMicrophone(Microphone::Live));
        deliver_event(&mut status, ChildEvent::SessionMuted(true));
        assert!(status.muted);
        assert_eq!(status.microphone, Some(Microphone::Live));
        deliver_event(&mut status, ChildEvent::SessionMuted(false));
        assert!(!status.muted);
        deliver_event(&mut status, ChildEvent::SessionReconnecting);
        assert_eq!(status.microphone, None);
        assert!(status.audio, "Mute stays available while reconnecting");
        assert_eq!(status.text, "Reconnecting…");
        deliver_event(&mut status, ChildEvent::SessionAudioUnavailable);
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
        deliver_event(
            &mut status,
            crate::events::ChildEvent::SessionEnded {
                reason: "macbook took over this desktop".into(),
            },
        );
        let proc = Proc {
            child: None,
            stdin: None,
            status: Arc::new(Mutex::new(status.clone())),
            exited: Some("Ended".into()),
            stopped: false,
            label: String::new(),
            hears_quit: false,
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
            label: String::new(),
            hears_quit: false,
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
            label: String::new(),
            hears_quit: false,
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
    fn get_without_a_folder_names_the_local_receive_folder() {
        assert_eq!(
            receive_folder_label(Some(std::path::Path::new(r"C:\Users\me\Downloads"))),
            r"C:\Users\me\Downloads"
        );
        assert_eq!(receive_folder_label(None), "received-files folder");
        assert_eq!(
            receive_folder_label(Some(std::path::Path::new(""))),
            "received-files folder"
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
    fn send_and_get_args_preserve_small_custom_speed_limit() {
        let paths = [PathBuf::from("video.mp4")];
        let remote = ["~/renders/intro.mp4".to_owned()];
        let limit = Some(0.025);
        let send = send_args("room-pc", 9090, Route::Auto, &paths, None, limit);
        let get = get_args_with_limit("room-pc", 9090, Route::Auto, &remote, None, limit);

        for args in [send, get] {
            let arg = args.iter().find(|arg| arg.starts_with("--limit="));
            assert_eq!(arg.map(String::as_str), Some("--limit=0.025"));
        }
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

    #[test]
    fn clamp_initial_viewport_enforces_minimum_window_size() {
        let tiny = clamp_initial_viewport(
            egui::ViewportBuilder::default()
                .with_inner_size([64.0, 64.0])
                .with_min_inner_size(MIN_WINDOW_SIZE),
        );
        assert_eq!(tiny.inner_size, Some(egui::Vec2::from(MIN_WINDOW_SIZE)));
        assert_eq!(tiny.min_inner_size, Some(egui::Vec2::from(MIN_WINDOW_SIZE)));

        let partial = clamp_initial_viewport(
            egui::ViewportBuilder::default()
                .with_inner_size([300.0, 700.0])
                .with_min_inner_size(MIN_WINDOW_SIZE),
        );
        assert_eq!(partial.inner_size, Some(egui::vec2(560.0, 700.0)));

        let normal = clamp_initial_viewport(
            egui::ViewportBuilder::default()
                .with_inner_size([1200.0, 800.0])
                .with_min_inner_size(MIN_WINDOW_SIZE),
        );
        assert_eq!(normal.inner_size, Some(egui::vec2(1200.0, 800.0)));

        let missing = clamp_initial_viewport(egui::ViewportBuilder::default());
        assert_eq!(
            missing.inner_size,
            Some(egui::Vec2::from(DEFAULT_WINDOW_SIZE))
        );
        assert_eq!(
            missing.min_inner_size,
            Some(egui::Vec2::from(MIN_WINDOW_SIZE))
        );
    }
}
