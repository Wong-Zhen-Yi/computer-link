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

mod dialogs;
mod folders;
mod theme;
mod updates;
mod view;
mod widgets;

use crate::hosting;
use crate::lan::Route;
use crate::settings::{APP_ID, Settings};
use crate::tailnet::{self, Node};
use crate::{client, launcher, media, net, proto, web};

const REFRESH_EVERY: Duration = Duration::from_secs(15);
const LOG_LINES: usize = 500;

pub struct Launch {
    pub address: String,
    pub port: u16,
    pub video: bool,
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
        "the ORD window needs a graphical session. Run it from your desktop, or use `cl --help` for terminal commands"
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
    open_window(None, Some(signals))
}

fn open_window(launch: Option<Launch>, signals: Option<launcher::Signals>) -> Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Open Remote Desktop")
            .with_app_id(APP_ID)
            .with_inner_size([1380.0, 850.0])
            .with_min_inner_size([560.0, 420.0]),
        persist_window: launch.is_none(),
        ..Default::default()
    };
    eframe::run_native(
        "Open Remote Desktop",
        options,
        Box::new(move |cc| {
            let mut app = Gui::new(cc)?;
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
    devices: Vec<Device>,
    port: Option<u16>,
    refreshing: bool,
}

/// A child `ord` process and the last thing it said.
struct Proc {
    child: Option<Child>,
    /// Takes commands such as `mute`, one per line (see `client::read_commands`).
    stdin: Option<ChildStdin>,
    status: Arc<Mutex<Status>>,
    exited: Option<String>,
}

#[derive(Clone, Default)]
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
    error: Option<String>,
}

impl Proc {
    fn spawn(
        args: &[String],
        label: String,
        debug_logs: bool,
        log: Log,
        ctx: egui::Context,
        interpret: fn(&mut Status, &str),
    ) -> Result<Self> {
        let exe = std::env::current_exe().context("cannot find the ord program")?;
        let mut command = Command::new(exe);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(crate::CREATE_NO_WINDOW);
        }
        if debug_logs {
            command.env("RUST_LOG", "ord=debug");
        }
        let mut child = command
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("could not start ord")?;
        let stdin = child.stdin.take();
        let status = Arc::new(Mutex::new(Status::default()));
        let out: Box<dyn Read + Send> = Box::new(child.stdout.take().unwrap());
        let err: Box<dyn Read + Send> = Box::new(child.stderr.take().unwrap());
        for stream in [out, err] {
            let (status, log, ctx, label) =
                (status.clone(), log.clone(), ctx.clone(), label.clone());
            std::thread::spawn(move || {
                for line in BufReader::new(stream).lines().map_while(Result::ok) {
                    let (level, msg) = split_log_line(&line);
                    push_log(&log, format!("{label}: {msg}"));
                    {
                        let mut s = status.lock().unwrap();
                        if level == "ERROR" {
                            s.error = Some(msg.to_string());
                        }
                        interpret(&mut s, msg);
                    }
                    ctx.request_repaint();
                }
            });
        }
        Ok(Self {
            child: Some(child),
            stdin,
            status,
            exited: None,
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

    fn status(&self) -> Status {
        self.status.lock().unwrap().clone()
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
        self.exited.get_or_insert_with(|| "Stopped".into());
        self.stdin = None;
        std::thread::spawn(move || {
            #[cfg(unix)]
            {
                let _ = Command::new("kill")
                    .args(["-INT", &child.id().to_string()])
                    .status();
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
    if msg.starts_with("connected to ") {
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
    } else if msg.contains(" fps, ") {
        s.stats = msg.to_string();
    } else if let Some(reason) = msg.strip_prefix("session ended: ") {
        s.text = format!("Ended: {reason}");
    } else if msg.starts_with("Tailscale is relaying") {
        s.relayed = true;
        s.text = "Connected through a Tailscale relay (slower)".into();
    } else if msg.starts_with("LAN unavailable") {
        s.text = "No shared LAN, trying Tailscale…".into();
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
            }
            None => s.stats = format!("to {rest}"),
        }
    } else if msg.starts_with("sending ")
        || msg.starts_with("sent ")
        || msg.starts_with("could not send ")
    {
        s.files = msg.to_string();
    }
}

struct Session {
    device: String,
    mode: &'static str,
    proc: Proc,
}

/// The device the workspace shows.
#[derive(Default)]
struct Selection {
    device: String,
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
    route: Route,
    address: String,
    settings: Settings,
    received_folder: String,
    remote_port: u16,
    capabilities: Result<media::Capabilities>,
    decoder: String,
    host: hosting::State,
    #[cfg(any(target_os = "linux", windows))]
    registration: String,
    #[cfg(any(target_os = "linux", windows))]
    host_job: Option<tokio::sync::oneshot::Receiver<Result<()>>>,
    #[cfg(any(target_os = "linux", windows))]
    host_poll: Option<tokio::sync::oneshot::Receiver<Result<hosting::State>>>,
    #[cfg(any(target_os = "linux", windows))]
    last_host_poll: Option<Instant>,
    sessions: Vec<Session>,
    /// Files dropped on the launcher, waiting for a device to send them to.
    outgoing: Vec<PathBuf>,
    /// The folder on each host that files sent from here go to, when it
    /// isn't the host's own received-files folder.
    send_folders: HashMap<String, String>,
    /// The open "choose a folder" window.
    browser: Option<folders::Browser>,
    log: Log,
    show_log: bool,
    debug_logs: bool,
    save_preferences: bool,
    notice: Option<String>,
    /// Whether the phone pairing window is open.
    pairing: bool,
    /// Phone access as the host last reported it.
    phone: Option<web::Status>,
    phone_read: Option<Instant>,
    /// When the pairing link was last copied, to show "Copied" briefly.
    pairing_copied: Option<Instant>,
    /// Whether the pairing window shows the MagicDNS link instead of the
    /// direct one.
    pairing_named: bool,
    /// "Check for updates" and the update it may be installing.
    updates: updates::Updates,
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
            route: stored("route")
                .as_deref()
                .and_then(Route::from_arg)
                .unwrap_or_default(),
            address: String::new(),
            settings,
            received_folder: String::new(),
            remote_port: stored_port("remote_port"),
            capabilities: media::Capabilities::detect(),
            decoder: stored("decoder").unwrap_or_default(),
            host: hosting::State::Stopped,
            #[cfg(any(target_os = "linux", windows))]
            registration: String::new(),
            #[cfg(any(target_os = "linux", windows))]
            host_job: None,
            #[cfg(any(target_os = "linux", windows))]
            host_poll: None,
            #[cfg(any(target_os = "linux", windows))]
            last_host_poll: None,
            sessions: Vec::new(),
            outgoing: Vec::new(),
            send_folders: stored("send_folders")
                .and_then(|json| serde_json::from_str(&json).ok())
                .unwrap_or_default(),
            browser: None,
            log: Arc::default(),
            show_log: false,
            debug_logs: stored("debug_logs").as_deref() == Some("true"),
            save_preferences: true,
            notice,
            pairing: false,
            phone: None,
            phone_read: None,
            pairing_copied: None,
            pairing_named: false,
            updates: updates::Updates::default(),
        })
    }

    fn launch(&mut self, ctx: &egui::Context, launch: Launch) {
        self.save_preferences = false;
        self.remote_port = launch.port;
        self.manual_target = true;
        self.selection.device = launch.address.clone();
        if launch.video {
            self.open_videos_of(launch.address, launch.port);
        } else {
            self.view_only = launch.view_only;
            self.connect(ctx, launch.address.clone(), launch.address);
        }
    }

    /// Reloads the device list from Tailscale and asks each online device
    /// whether it is hosting.
    fn refresh(&mut self, ctx: egui::Context, force: bool) {
        let state = self.tailnet.clone();
        let port = self.remote_port;
        {
            let mut s = state.lock().unwrap();
            if s.refreshing {
                return;
            }
            if s.port != Some(port) {
                s.port = Some(port);
                for device in &mut s.devices {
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
            let status = match tailnet::status().await {
                Ok(status) => status,
                Err(e) => return finish(&state, &ctx, |t| t.error = Some(format!("{e:#}"))),
            };
            let me = status.self_node.clone();
            let mut devices: Vec<Device> = status
                .hosts()
                .map(|p| Device {
                    node: p.clone(),
                    app: if p.online {
                        AppState::Checking
                    } else {
                        AppState::Offline
                    },
                })
                .collect();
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
                        .find(|o| o.node.dns_name == d.node.dns_name)
                        && d.node.online
                        && old.app != AppState::Offline
                    {
                        d.app = old.app.clone();
                    }
                }
                t.me = Some(me);
                t.error = None;
                t.devices = devices.clone();
            }
            ctx.request_repaint();

            let Ok(endpoint) = net::client() else {
                return finish(&state, &ctx, |_| {});
            };
            let probes: Vec<_> = devices
                .iter()
                .filter(|d| d.node.online)
                .filter_map(|d| Some((d.node.dns_name.clone(), d.node.ipv4()?)))
                .map(|(name, ip)| {
                    let endpoint = endpoint.clone();
                    tokio::spawn(async move {
                        let addr = SocketAddr::new(ip, port);
                        let app = match tokio::time::timeout(
                            Duration::from_secs(3),
                            client::probe(&endpoint, addr),
                        )
                        .await
                        {
                            Ok(Ok(info)) if info.busy => AppState::Busy,
                            Ok(Ok(_)) => AppState::Ready,
                            Ok(Err(e)) if e.to_string().contains("refused") => {
                                AppState::Refused(format!("{e:#}"))
                            }
                            _ => AppState::NotHosting,
                        };
                        (name, app)
                    })
                })
                .collect();
            for probe in probes {
                if let Ok((name, app)) = probe.await {
                    if let Some(d) = state
                        .lock()
                        .unwrap()
                        .devices
                        .iter_mut()
                        .find(|d| d.node.dns_name == name)
                    {
                        d.app = app;
                    }
                    ctx.request_repaint();
                }
            }
            finish(&state, &ctx, |_| {});
        });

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
            Ok(())
        }) {
            Ok(settings) => self.settings = settings,
            Err(e) => {
                self.settings = previous;
                self.notice = Some(format!("{e:#}"));
            }
        }
    }

    #[cfg(any(target_os = "linux", windows))]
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

    #[cfg(any(target_os = "linux", windows))]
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
                    self.host = match result {
                        Ok(Ok(state)) => state,
                        Ok(Err(e)) => hosting::State::Blocked(format!("{e:#}")),
                        Err(e) => hosting::State::Blocked(e.to_string()),
                    };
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
            let _ = ready.send(hosting::status().await);
            ctx.request_repaint();
        });
        if let Ok(settings) = Settings::read() {
            self.settings.autostart = settings.autostart;
        }
        self.registration = match hosting::startup_status(&self.settings) {
            Ok(text) => text.into(),
            Err(e) => e.to_string(),
        };
    }

    fn connect(&mut self, ctx: &egui::Context, target: String, label: String) {
        let mut args = vec![
            "connect".to_string(),
            target,
            "--profile".into(),
            "game".into(),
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
        args.push(format!("--via={}", self.route.as_arg()));
        self.open_process(&args, label, "Work / Game", "Connecting…", ctx);
    }

    fn send_files(&mut self, ctx: &egui::Context, target: String, label: String) {
        let mut args = vec![
            "send".to_string(),
            target.clone(),
            "--port".into(),
            self.remote_port.to_string(),
            format!("--via={}", self.route.as_arg()),
        ];
        if let Some(folder) = self.send_folders.get(&target) {
            args.push(format!("--to={folder}"));
        }
        args.push("--".into());
        args.extend(
            self.outgoing
                .iter()
                .map(|p| p.to_string_lossy().into_owned()),
        );
        if self.open_process(&args, label, "Files", "Connecting…", ctx) {
            self.outgoing.clear();
        }
    }

    /// The address of a device's Videos page, from the device list.
    fn videos_url(&self, device: &str) -> Option<String> {
        let tailnet = self.tailnet.lock().unwrap();
        let node = tailnet
            .devices
            .iter()
            .map(|d| &d.node)
            .chain(tailnet.me.as_ref())
            .find(|n| n.short_name() == device || n.dns() == device)?;
        (!node.dns().is_empty()).then(|| crate::videos::url(node.dns(), self.remote_port))
    }

    fn open_videos(&mut self, url: &str) {
        if let Err(e) = open::that_detached(url) {
            self.notice = Some(format!("Could not open a browser for {url}: {e}"));
        }
    }

    /// Opens Videos for a name or address the device list may not hold yet.
    fn open_videos_of(&self, device: String, port: u16) {
        self.rt.spawn(async move {
            let url = match tailnet::status().await {
                Ok(status) => status
                    .find(&device)
                    .filter(|n| !n.dns().is_empty())
                    .map(|n| crate::videos::url(n.dns(), port)),
                Err(e) => {
                    log::warn!("could not find {device}: {e:#}");
                    return;
                }
            };
            match url {
                Some(url) => {
                    if let Err(e) = open::that_detached(&url) {
                        log::warn!("could not open a browser for {url}: {e}");
                    }
                }
                None => log::warn!("{device} has no MagicDNS name, which Videos needs"),
            }
        });
    }

    fn open_process(
        &mut self,
        args: &[String],
        label: String,
        mode: &'static str,
        status: &str,
        ctx: &egui::Context,
    ) -> bool {
        if self.update_installed() {
            // This program's file was replaced, so it can't start itself.
            self.notice = Some("ORD was updated. Click Restart to update first.".into());
            return false;
        }
        match Proc::spawn(
            args,
            label.clone(),
            self.debug_logs,
            self.log.clone(),
            ctx.clone(),
            interpret_session,
        ) {
            Ok(p) => {
                {
                    let mut current = p.status.lock().unwrap();
                    if current.text.is_empty() {
                        current.text = status.into();
                    }
                }
                self.sessions.push(Session {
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

impl eframe::App for Gui {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let Some(signals) = &mut self.launcher else {
            return;
        };
        match signals.poll() {
            Ok(Some(launcher::Request::Close)) => {
                ctx.send_viewport_cmd(egui::ViewportCommand::Close)
            }
            Ok(Some(launcher::Request::Focus)) => {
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
                log::warn!("ORD stopped listening for restart requests: {e:#}");
                self.launcher = None;
                return;
            }
        }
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
        storage.set_string("route", self.route.as_arg().into());
        storage.set_string("remote_port", self.remote_port.to_string());
        storage.set_string("decoder", self.decoder.clone());
        storage.set_string("debug_logs", self.debug_logs.to_string());
        if let Ok(json) = serde_json::to_string(&self.send_folders) {
            storage.set_string("send_folders", json);
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.refresh(ctx.clone(), false);
        #[cfg(any(target_os = "linux", windows))]
        self.poll_host(&ctx);
        self.poll_updates();
        // Keep child-process state and timers current even when idle.
        ctx.request_repaint_after(Duration::from_secs(1));
        self.show(ui);
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        for s in &mut self.sessions {
            s.proc.stop();
        }
        // Give children a moment to say goodbye before the launcher exits.
        std::thread::sleep(Duration::from_millis(300));
    }
}

impl Gui {
    /// Saves `folder` as where received files go, or Downloads for `None`.
    fn set_received(&mut self, folder: Option<PathBuf>) {
        let folder = match folder {
            None => None,
            Some(path) if !path.is_absolute() => {
                self.notice = Some("Enter an absolute folder path.".into());
                return;
            }
            Some(path) => match path.canonicalize() {
                Ok(path) if path.is_dir() => Some(path),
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

    fn select_device(&mut self, target: &str, manual: bool) {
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
                })
                .collect();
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
            ctx.run_ui(input, |ui| eframe::App::ui(app, ui, frame))
        };
        render(&mut app, &mut frame, 1380.0, vec![]);
        assert_eq!(app.selection.device, "studio");
        app.outgoing.push("queued.txt".into());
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
        assert_eq!(app.outgoing, vec![PathBuf::from("queued.txt")]);
        render(&mut app, &mut frame, 560.0, vec![]);
    }

    #[test]
    fn session_rows_keep_their_height_and_their_buttons_work() {
        let ctx = egui::Context::default();
        let mut app = Gui::new(&eframe::CreationContext::_new_kittest(ctx.clone())).unwrap();
        app.last_refresh = Some(Instant::now());
        app.tailnet.lock().unwrap().port = Some(app.remote_port);
        for device in ["first", "second"] {
            app.sessions.push(Session {
                device: device.into(),
                mode: "Files",
                proc: Proc {
                    child: None,
                    stdin: None,
                    status: Arc::default(),
                    exited: Some("Ended".into()),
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
            ctx.run_ui(input, |ui| eframe::App::ui(app, ui, &mut frame))
        };
        render(&mut app, vec![]);
        let output = render(&mut app, vec![]);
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
}
