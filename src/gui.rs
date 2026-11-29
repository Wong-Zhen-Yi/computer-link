//! Launcher and device browser. Each outgoing session runs in its own process.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use eframe::egui::{self, Color32, RichText};

use crate::hosting;
use crate::lan::Route;
use crate::proto::{LibraryReply, LibraryRequest, MediaPath};
use crate::settings::{APP_ID, Settings};
use crate::tailnet::{self, Node, Path};
use crate::{client, launcher, library, media, net, proto, web};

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
        "the ORD window needs a graphical session. Run it from your desktop, or use `ord --help` for terminal commands"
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
            .with_inner_size([820.0, 640.0])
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
    status: Arc<Mutex<Status>>,
    exited: Option<String>,
}

#[derive(Clone, Default)]
struct Status {
    /// The most relevant recent line, already interpreted for display.
    text: String,
    /// The latest stats line from a session.
    stats: String,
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
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .context("could not start ord")?;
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
            status,
            exited: None,
        })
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
fn split_log_line(line: &str) -> (&str, &str) {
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
        s.stats = msg.trim_start_matches("connected to ").to_string();
    } else if msg.contains(" fps, ") {
        s.stats = msg.to_string();
    } else if let Some(reason) = msg.strip_prefix("session ended: ") {
        s.text = format!("Ended: {reason}");
    } else if msg.starts_with("Tailscale is relaying") {
        s.text = "Connected through a Tailscale relay (slower)".into();
    } else if msg.starts_with("LAN unavailable") {
        s.text = "No shared LAN, trying Tailscale…".into();
    } else if let Some(rest) = msg.strip_prefix("sending to ") {
        s.text = "Sending files".into();
        s.stats = format!("to {rest}");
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

#[derive(Default)]
struct Browser {
    device: String,
    target: String,
    port: u16,
    roots: Vec<proto::LibraryRoot>,
    path: Option<MediaPath>,
    entries: Vec<proto::MediaEntry>,
    more: bool,
    pending: Option<tokio::sync::oneshot::Receiver<Result<LibraryReply>>>,
    error: Option<String>,
}

impl Browser {
    fn open(&mut self, rt: &tokio::runtime::Runtime, port: u16, request: LibraryRequest) {
        self.error = None;
        self.more = false;
        match &request {
            LibraryRequest::Roots => {
                self.target = self.device.trim().into();
                self.port = port;
                self.roots.clear();
                self.path = None;
                self.entries.clear();
            }
            LibraryRequest::Browse { path, after } => {
                self.path = Some(path.clone());
                if after.is_none() {
                    self.entries.clear();
                }
            }
            LibraryRequest::Open { .. } => return,
        }
        let target = self.target.clone();
        let port = self.port;
        let (ready, pending) = tokio::sync::oneshot::channel();
        self.pending = Some(pending);
        rt.spawn(async move {
            let _ = ready.send(library::browse(target, port, request).await);
        });
    }
}

struct Gui {
    /// Restart and focus requests, when this window is the launcher.
    launcher: Option<launcher::Signals>,
    rt: tokio::runtime::Runtime,
    tailnet: Arc<Mutex<Tailnet>>,
    last_refresh: Option<Instant>,
    video_tab: bool,
    browser: Browser,
    view_only: bool,
    route: Route,
    address: String,
    settings: Settings,
    library_folder: String,
    received_folder: String,
    remote_port: u16,
    capabilities: Result<media::Capabilities>,
    decoder: String,
    host: hosting::State,
    #[cfg(target_os = "linux")]
    registration: String,
    #[cfg(target_os = "linux")]
    host_job: Option<tokio::sync::oneshot::Receiver<Result<()>>>,
    #[cfg(target_os = "linux")]
    host_poll: Option<tokio::sync::oneshot::Receiver<Result<hosting::State>>>,
    #[cfg(target_os = "linux")]
    last_host_poll: Option<Instant>,
    sessions: Vec<Session>,
    /// Files dropped on the launcher, waiting for a device to send them to.
    outgoing: Vec<PathBuf>,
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
}

impl Gui {
    fn new(cc: &eframe::CreationContext<'_>) -> Result<Self> {
        let mut style = (*cc.egui_ctx.global_style()).clone();
        style.spacing.item_spacing = egui::vec2(8.0, 8.0);
        style.spacing.button_padding = egui::vec2(10.0, 5.0);
        cc.egui_ctx.set_global_style(style);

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
            video_tab: false,
            browser: Browser::default(),
            view_only: stored("view_only").as_deref() == Some("true"),
            route: stored("route")
                .as_deref()
                .and_then(Route::from_arg)
                .unwrap_or_default(),
            address: String::new(),
            settings,
            library_folder: String::new(),
            received_folder: String::new(),
            remote_port: stored_port("remote_port"),
            capabilities: media::Capabilities::detect(),
            decoder: stored("decoder").unwrap_or_default(),
            host: hosting::State::Stopped,
            #[cfg(target_os = "linux")]
            registration: String::new(),
            #[cfg(target_os = "linux")]
            host_job: None,
            #[cfg(target_os = "linux")]
            host_poll: None,
            #[cfg(target_os = "linux")]
            last_host_poll: None,
            sessions: Vec::new(),
            outgoing: Vec::new(),
            log: Arc::default(),
            show_log: false,
            debug_logs: stored("debug_logs").as_deref() == Some("true"),
            save_preferences: true,
            notice,
            pairing: false,
            phone: None,
            phone_read: None,
        })
    }

    fn launch(&mut self, ctx: &egui::Context, launch: Launch) {
        self.save_preferences = false;
        self.remote_port = launch.port;
        self.video_tab = launch.video;
        if launch.video {
            self.browser.device = launch.address;
            self.browser
                .open(&self.rt, launch.port, LibraryRequest::Roots);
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
            settings.libraries.retain(|folder| {
                edit.libraries.contains(folder) || !previous.libraries.contains(folder)
            });
            for folder in &edit.libraries {
                if !previous.libraries.contains(folder) && !settings.libraries.contains(folder) {
                    anyhow::ensure!(
                        settings.libraries.len() < library::MAX_ROOTS,
                        "the library list is full"
                    );
                    settings.libraries.push(folder.clone());
                }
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

    #[cfg(target_os = "linux")]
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

    #[cfg(target_os = "linux")]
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
            target,
            "--port".into(),
            self.remote_port.to_string(),
            "--".into(),
        ];
        args.extend(
            self.outgoing
                .drain(..)
                .map(|p| p.to_string_lossy().into_owned()),
        );
        self.open_process(&args, label, "Files", "Connecting…", ctx);
    }

    fn play(&mut self, target: String, port: u16, path: MediaPath, ctx: &egui::Context) {
        let label = path.parts.last().cloned().unwrap_or_else(|| "Video".into());
        let path = match serde_json::to_string(&path) {
            Ok(path) => path,
            Err(e) => {
                self.notice = Some(e.to_string());
                return;
            }
        };
        let args = ["play".to_string(), target, port.to_string(), path];
        self.open_process(&args, label, "Video", "Player opened", ctx);
    }

    fn open_process(
        &mut self,
        args: &[String],
        label: String,
        mode: &'static str,
        status: &str,
        ctx: &egui::Context,
    ) {
        match Proc::spawn(
            args,
            label.clone(),
            self.debug_logs,
            self.log.clone(),
            ctx.clone(),
            interpret_session,
        ) {
            Ok(p) => {
                p.status.lock().unwrap().text = status.into();
                self.sessions.push(Session {
                    device: label,
                    mode,
                    proc: p,
                });
            }
            Err(e) => self.notice = Some(format!("{e:#}")),
        }
    }
}

fn dot(ui: &mut egui::Ui, color: Color32) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
    ui.painter().circle_filled(rect.center(), 4.5, color);
}

fn green(ui: &egui::Ui) -> Color32 {
    if ui.visuals().dark_mode {
        Color32::from_rgb(80, 200, 120)
    } else {
        Color32::from_rgb(30, 140, 70)
    }
}

fn amber(ui: &egui::Ui) -> Color32 {
    if ui.visuals().dark_mode {
        Color32::from_rgb(235, 180, 70)
    } else {
        Color32::from_rgb(180, 110, 0)
    }
}

fn card<R>(ui: &mut egui::Ui, title: &str, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    ui.label(RichText::new(title).strong().size(15.0));
    egui::Frame::group(ui.style())
        .inner_margin(12.0)
        .corner_radius(8.0)
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            add(ui)
        })
        .inner
}

/// Draws `text` as a QR code, with the quiet zone scanners need around it.
fn qr_code(ui: &mut egui::Ui, text: &str, size: f32) {
    let Ok(code) = qrcode::QrCode::new(text.as_bytes()) else {
        ui.label("This address is too long for a QR code.");
        return;
    };
    let modules = code.width();
    const QUIET: usize = 4;
    let total = modules + 2 * QUIET;
    let cell = (size / total as f32).floor().max(1.0);
    let side = cell * total as f32;
    let (rect, _) = ui.allocate_exact_size(egui::vec2(side, side), egui::Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 4.0, Color32::WHITE);
    for (i, color) in code.to_colors().into_iter().enumerate() {
        if color != qrcode::Color::Dark {
            continue;
        }
        let (x, y) = ((i % modules + QUIET) as f32, (i / modules + QUIET) as f32);
        let min = rect.min + egui::vec2(x * cell, y * cell);
        painter.rect_filled(
            egui::Rect::from_min_size(min, egui::vec2(cell, cell)),
            0.0,
            Color32::BLACK,
        );
    }
}

fn port_setting(ui: &mut egui::Ui, label: &str, port: &mut u16) {
    let label = ui.label(label);
    ui.add(
        egui::DragValue::new(port)
            .range(1..=u16::MAX)
            .update_while_editing(false),
    )
    .labelled_by(label.id);
}

fn codec_setting(ui: &mut egui::Ui, label: &str, value: &mut String, candidates: &[&str]) {
    let label = ui.label(label);
    egui::ComboBox::from_id_salt(label.id)
        .selected_text(if value.is_empty() {
            "Automatic"
        } else {
            value.as_str()
        })
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .show_ui(ui, |ui| {
            if ui.selectable_label(value.is_empty(), "Automatic").clicked() {
                value.clear();
                ui.close();
            }
            for &candidate in candidates {
                if ui.selectable_label(value == candidate, candidate).clicked() {
                    *value = candidate.into();
                    ui.close();
                }
            }
            ui.separator();
            let edit = ui.label("Custom GStreamer element");
            let edit = ui.text_edit_singleline(value).labelled_by(edit.id);
            if edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                ui.close();
            }
        })
        .response
        .labelled_by(label.id);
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
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        self.refresh(ctx.clone(), false);
        #[cfg(target_os = "linux")]
        self.poll_host(&ctx);
        // Keep child-process state and timers current even when idle.
        ctx.request_repaint_after(Duration::from_secs(1));

        let tailnet = {
            let t = self.tailnet.lock().unwrap();
            (
                t.me.clone(),
                t.error.clone(),
                t.devices.clone(),
                t.refreshing,
                t.port,
            )
        };
        let (me, ts_error, devices, refreshing, probe_port) = tailnet;

        egui::Panel::top("header").show(ui, |ui| {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.heading(RichText::new("Open Remote Desktop").strong());
                ui.with_layout(
                    egui::Layout::right_to_left(egui::Align::Center),
                    |ui| match (&me, &ts_error) {
                        (_, Some(e)) => {
                            ui.label(RichText::new(e).color(ui.visuals().error_fg_color));
                            dot(ui, ui.visuals().error_fg_color);
                        }
                        (Some(me), None) => {
                            let ip = me.ipv4().map(|i| i.to_string()).unwrap_or_default();
                            ui.label(format!("Tailscale: {} · {ip}", me.short_name()));
                            dot(ui, green(ui));
                        }
                        (None, None) => {
                            ui.label("Checking Tailscale…");
                            ui.spinner();
                        }
                    },
                );
            });
            ui.add_space(4.0);
        });

        egui::Panel::bottom("activity").show(ui, |ui| {
            ui.horizontal(|ui| {
                let label = if self.show_log {
                    "Hide activity"
                } else {
                    "Show activity"
                };
                if ui.selectable_label(false, label).clicked() {
                    self.show_log = !self.show_log;
                }
                if let Some(notice) = self.notice.clone() {
                    ui.label(RichText::new(notice).color(ui.visuals().error_fg_color));
                    if ui.small_button("✕").clicked() {
                        self.notice = None;
                    }
                }
            });
            if self.show_log {
                ui.checkbox(&mut self.debug_logs, "Debug logs for new sessions");
                egui::ScrollArea::vertical()
                    .max_height(160.0)
                    .stick_to_bottom(true)
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        for line in self.log.lock().unwrap().iter() {
                            ui.label(RichText::new(line).monospace().small());
                        }
                    });
            }
        });

        for file in ctx.input(|i| i.raw.dropped_files.clone()) {
            let path = file.path().to_path_buf();
            if path.is_dir() {
                self.notice = Some(format!(
                    "{} is a folder; only files can be sent",
                    path.display()
                ));
            } else if !self.outgoing.contains(&path) {
                self.outgoing.push(path);
            }
        }
        let hovering = ctx.input(|i| !i.raw.hovered_files.is_empty());

        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                if hovering {
                    card(ui, "Send files", |ui| {
                        ui.label("Drop to choose a device to send them to.");
                    });
                    ui.add_space(8.0);
                }
                self.files_card(ui, &ctx, &devices);
                self.host_card(ui);
                ui.add_space(8.0);
                self.sessions_card(ui);
                ui.horizontal(|ui| {
                    ui.selectable_value(&mut self.video_tab, false, "Work / Game");
                    ui.selectable_value(&mut self.video_tab, true, "Video");
                });
                if self.video_tab {
                    self.video_card(ui, &ctx, &devices);
                } else {
                    self.devices_card(ui, &ctx, &devices, refreshing, probe_port);
                }
            });
        });
        if self.pairing {
            self.pairing_window(&ctx, me.as_ref());
        }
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
    fn host_card(&mut self, ui: &mut egui::Ui) {
        let hosting = self.host.active();
        #[cfg(target_os = "linux")]
        let changing = self.host_job.is_some();
        #[cfg(not(target_os = "linux"))]
        let changing = false;
        card(ui, "This computer", |ui| {
            ui.horizontal(|ui| {
                let (text, detail, color) = match &self.host {
                    hosting::State::Stopped => {
                        ("Hosting stopped", "", ui.visuals().weak_text_color())
                    }
                    hosting::State::Starting => ("Starting host…", "", amber(ui)),
                    hosting::State::Waiting(why) => {
                        ("Waiting for Tailscale", why.as_str(), amber(ui))
                    }
                    hosting::State::Ready(addr) => {
                        ("Ready for connections", addr.as_str(), green(ui))
                    }
                    hosting::State::Busy(who) => {
                        ("Desktop session in progress", who.as_str(), green(ui))
                    }
                    hosting::State::Blocked(why) => {
                        ("Hosting blocked", why.as_str(), ui.visuals().error_fg_color)
                    }
                };
                dot(ui, color);
                ui.vertical(|ui| {
                    ui.label(RichText::new(text).strong());
                    if !detail.is_empty() {
                        ui.label(RichText::new(detail).small().weak());
                    }
                });
                #[cfg(target_os = "linux")]
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let action = if hosting {
                        "Stop hosting"
                    } else {
                        "Start hosting"
                    };
                    if ui
                        .add_enabled(!changing, egui::Button::new(action))
                        .clicked()
                    {
                        if hosting {
                            self.host_action(ui.ctx(), hosting::stop());
                        } else {
                            self.host_action(ui.ctx(), hosting::start());
                        }
                    }
                });
            });
            #[cfg(target_os = "linux")]
            ui.horizontal(|ui| {
                let mut enabled = self.settings.autostart && self.registration == "Enabled";
                if ui
                    .add_enabled(
                        !changing,
                        egui::Checkbox::new(&mut enabled, "Host at sign-in"),
                    )
                    .changed()
                {
                    self.host_action(ui.ctx(), hosting::set_autostart(enabled));
                }
                ui.label(RichText::new(&self.registration).small().weak());
            });
            #[cfg(not(target_os = "linux"))]
            ui.label("Run ord host to host in the foreground.");
            ui.add_enabled_ui(!hosting && !changing, |ui| {
                let previous = self.settings.clone();
                ui.horizontal_wrapped(|ui| {
                    port_setting(ui, "Host port", &mut self.settings.port);
                    let encoders = self.capabilities.as_ref().map_or(&[][..], |c| &c.encoders);
                    codec_setting(ui, "Encoder", &mut self.settings.encoder, encoders);
                });
                if self.settings.port != previous.port || self.settings.encoder != previous.encoder
                {
                    self.save_host_settings(previous);
                }
            });
            ui.horizontal_wrapped(|ui| {
                if ui
                    .button("Pair a phone or tablet")
                    .on_hover_text(
                        "Show a QR code that opens ORD in Chrome on your phone or tablet",
                    )
                    .clicked()
                {
                    self.pairing = true;
                    self.phone_read = None;
                }
                ui.label(
                    RichText::new("Phones and tablets connect from Chrome; they can't host.")
                        .small()
                        .weak(),
                );
            });
            ui.add_enabled_ui(!changing, |ui| {
                ui.collapsing("Shared video folders", |ui| {
                    let mut remove = None;
                    for (index, folder) in self.settings.libraries.iter().enumerate() {
                        ui.horizontal(|ui| {
                            ui.label(folder.display().to_string());
                            if ui.small_button("Remove").clicked() {
                                remove = Some(index);
                            }
                        });
                    }
                    if let Some(index) = remove {
                        let previous = self.settings.clone();
                        self.settings.libraries.remove(index);
                        self.save_host_settings(previous);
                    }
                    ui.horizontal(|ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut self.library_folder)
                                .hint_text("Absolute folder path")
                                .desired_width(240.0),
                        );
                        if ui
                            .add_enabled(
                                !self.library_folder.trim().is_empty()
                                    && self.settings.libraries.len() < library::MAX_ROOTS,
                                egui::Button::new("Share folder"),
                            )
                            .clicked()
                        {
                            self.add_library();
                        }
                    });
                });
            });
            ui.add_enabled_ui(!changing, |ui| {
                ui.collapsing("Received files", |ui| {
                    ui.label(
                        RichText::new(
                            "Files your other devices send to this computer are saved here.",
                        )
                        .small()
                        .weak(),
                    );
                    let mut change = None;
                    match &self.settings.received {
                        Some(folder) => {
                            ui.add(egui::Label::new(folder.display().to_string()).wrap());
                            ui.horizontal(|ui| {
                                if !folder.is_dir() {
                                    ui.label(
                                        RichText::new("Unavailable")
                                            .color(ui.visuals().error_fg_color),
                                    );
                                }
                                if ui.small_button("Use Downloads").clicked() {
                                    change = Some(None);
                                }
                            });
                        }
                        None => {
                            let downloads = crate::transfer::downloads()
                                .map(|d| d.display().to_string())
                                .unwrap_or_else(|e| e.to_string());
                            ui.add(egui::Label::new(format!("Downloads: {downloads}")).wrap());
                        }
                    }
                    ui.horizontal(|ui| {
                        let edit = ui.add(
                            egui::TextEdit::singleline(&mut self.received_folder)
                                .hint_text("Absolute folder path")
                                .desired_width(240.0),
                        );
                        let enter =
                            edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                        let path = self.received_folder.trim();
                        if (ui
                            .add_enabled(!path.is_empty(), egui::Button::new("Use folder"))
                            .clicked()
                            || enter)
                            && !path.is_empty()
                        {
                            change = Some(Some(PathBuf::from(path)));
                        }
                    });
                    if let Some(folder) = change {
                        self.set_received(folder);
                    }
                });
            });
            ui.collapsing("Diagnostics", |ui| match &self.capabilities {
                Ok(c) => {
                    ui.label(format!(
                        "H.264 encoders: {}",
                        media::format_candidates(&c.encoders)
                    ));
                    ui.label(format!(
                        "H.264 decoders: {}",
                        media::format_candidates(&c.decoders)
                    ));
                    ui.label(if c.desktop_audio {
                        "Desktop audio capture is supported on this OS"
                    } else {
                        "Desktop audio capture is unavailable on this OS"
                    });
                }
                Err(e) => {
                    ui.colored_label(ui.visuals().error_fg_color, format!("{e:#}"));
                }
            });
        });
    }

    /// A QR code a phone or tablet scans to open the phone web app in Chrome.
    fn pairing_window(&mut self, ctx: &egui::Context, me: Option<&Node>) {
        if self
            .phone_read
            .is_none_or(|t| t.elapsed() > Duration::from_secs(2))
        {
            self.phone = web::read_status();
            self.phone_read = Some(Instant::now());
        }
        let status = self.phone.clone();
        let url = status
            .as_ref()
            .map(|s| s.url.clone())
            .filter(|url| !url.is_empty())
            .or_else(|| {
                me.map(Node::dns)
                    .filter(|dns| !dns.is_empty())
                    .map(|dns| web::url(dns, self.settings.port))
            });
        let hosting = !cfg!(target_os = "linux") || self.host.active();
        let mut open = true;
        egui::Window::new("Pair a phone or tablet")
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .default_width(380.0)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .show(ctx, |ui| {
                let (text, color) = match &status {
                    _ if !hosting => (
                        "Start hosting first. This computer serves the phone app.".to_string(),
                        amber(ui),
                    ),
                    Some(s) if s.ready => (
                        "Ready. Scan the code with your phone's camera.".to_string(),
                        green(ui),
                    ),
                    Some(web::Status {
                        problem: Some(why), ..
                    }) => (
                        format!("Phone access is off: {why}"),
                        ui.visuals().error_fg_color,
                    ),
                    Some(_) => (
                        "Getting an HTTPS certificate from Tailscale…".to_string(),
                        amber(ui),
                    ),
                    None => (
                        "Waiting for the host. Restart hosting if this doesn't change.".to_string(),
                        amber(ui),
                    ),
                };
                ui.horizontal(|ui| {
                    dot(ui, color);
                    ui.add(egui::Label::new(RichText::new(text).strong()).wrap());
                });
                let Some(url) = url else {
                    ui.label("Turn on MagicDNS in the Tailscale admin console to get a link.");
                    return;
                };
                let link = format!("{url}?paired");
                ui.vertical_centered(|ui| qr_code(ui, &link, 232.0));
                ui.horizontal(|ui| {
                    ui.label(RichText::new(&url).monospace());
                    if ui.small_button("Copy").clicked() {
                        ui.ctx().copy_text(url.clone());
                    }
                });
                ui.separator();
                for step in [
                    "1. Install Tailscale on the phone or tablet and sign in with this account.",
                    "2. Scan the code and open the link in Chrome.",
                    "3. Add ORD to the Home screen from Chrome's menu to open it like an app.",
                ] {
                    ui.add(egui::Label::new(step).wrap());
                }
                ui.label(
                    RichText::new(
                        "The page lists the computers you can connect to. Phones and tablets \
                         can't host, so they never appear under Your devices.",
                    )
                    .small()
                    .weak(),
                );
            });
        if !open {
            self.pairing = false;
        }
    }

    fn add_library(&mut self) {
        let path = PathBuf::from(self.library_folder.trim());
        if !path.is_absolute() {
            self.notice = Some("Enter an absolute folder path.".into());
            return;
        }
        match path.canonicalize() {
            Ok(path) if path.is_dir() => {
                if !self.settings.libraries.contains(&path) {
                    let previous = self.settings.clone();
                    self.settings.libraries.push(path);
                    self.save_host_settings(previous);
                }
                self.library_folder.clear();
            }
            _ => self.notice = Some("The folder is unavailable.".into()),
        }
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

    fn video_card(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, devices: &[Device]) {
        let mut play = None;
        card(ui, "Video libraries", |ui| {
            ui.horizontal_wrapped(|ui| {
                port_setting(ui, "Remote port", &mut self.remote_port);
                let browser = &mut self.browser;
                let available = devices
                    .iter()
                    .filter(|d| matches!(d.app, AppState::Ready | AppState::Busy));
                egui::ComboBox::from_id_salt("video_device")
                    .selected_text(if browser.device.is_empty() {
                        "Choose a device"
                    } else {
                        &browser.device
                    })
                    .show_ui(ui, |ui| {
                        for device in available {
                            let name = device.node.short_name();
                            ui.selectable_value(&mut browser.device, name.to_string(), name);
                        }
                    });
                ui.add(
                    egui::TextEdit::singleline(&mut browser.device)
                        .hint_text("Tailscale name or IP")
                        .desired_width(160.0),
                );
                if ui
                    .add_enabled(
                        !browser.device.trim().is_empty(),
                        egui::Button::new("Browse"),
                    )
                    .clicked()
                {
                    browser.open(&self.rt, self.remote_port, LibraryRequest::Roots);
                }
            });
            if let Some(pending) = &mut self.browser.pending {
                match pending.try_recv() {
                    Ok(result) => {
                        self.browser.pending = None;
                        match result {
                            Ok(LibraryReply::Roots(roots)) => self.browser.roots = roots,
                            Ok(LibraryReply::Entries { entries, more }) => {
                                self.browser.entries.extend(entries);
                                self.browser.more = more;
                            }
                            Ok(_) => {
                                self.browser.error =
                                    Some("Unexpected reply from the media host.".into())
                            }
                            Err(e) => self.browser.error = Some(format!("{e:#}")),
                        }
                    }
                    Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {
                        ui.spinner();
                    }
                    Err(e) => {
                        self.browser.pending = None;
                        self.browser.error = Some(e.to_string());
                    }
                }
            }
            let browser = &mut self.browser;
            if let Some(error) = &browser.error {
                ui.colored_label(ui.visuals().error_fg_color, error);
            }
            if browser.pending.is_some() {
                return;
            }
            if let Some(path) = browser.path.clone() {
                ui.horizontal(|ui| {
                    if ui.button("Back").clicked() {
                        let mut parent = path.clone();
                        if parent.parts.pop().is_some() {
                            browser.open(
                                &self.rt,
                                self.remote_port,
                                LibraryRequest::Browse {
                                    path: parent,
                                    after: None,
                                },
                            );
                        } else {
                            browser.open(&self.rt, self.remote_port, LibraryRequest::Roots);
                        }
                    }
                    let root = browser
                        .roots
                        .iter()
                        .find(|r| r.id == path.library)
                        .map_or("Library", |root| root.name.as_str());
                    ui.label(
                        std::iter::once(root)
                            .chain(path.parts.iter().map(String::as_str))
                            .collect::<Vec<_>>()
                            .join(" / "),
                    );
                });
                if browser.pending.is_some() {
                    return;
                }
                egui::ScrollArea::vertical()
                    .id_salt("titles")
                    .max_height(420.0)
                    .show(ui, |ui| {
                        let mut folder = None;
                        for entry in &browser.entries {
                            ui.horizontal(|ui| {
                                if entry.directory {
                                    if ui.button(&entry.name).clicked() {
                                        folder = Some(entry.name.clone());
                                    }
                                } else {
                                    ui.label(&entry.name);
                                    if ui.small_button("Play").clicked() {
                                        let mut title = path.clone();
                                        title.parts.push(entry.name.clone());
                                        play = Some((browser.target.clone(), browser.port, title));
                                    }
                                }
                            });
                        }
                        if let Some(name) = folder {
                            let mut child = path.clone();
                            child.parts.push(name);
                            browser.open(
                                &self.rt,
                                self.remote_port,
                                LibraryRequest::Browse {
                                    path: child,
                                    after: None,
                                },
                            );
                        }
                    });
                if browser.more && ui.button("Show more").clicked() {
                    let after = browser.entries.last().map(|entry| entry.name.clone());
                    browser.open(
                        &self.rt,
                        self.remote_port,
                        LibraryRequest::Browse { path, after },
                    );
                } else if browser.entries.is_empty()
                    && browser.error.is_none()
                    && browser.pending.is_none()
                {
                    ui.label("No videos in this folder.");
                }
            } else {
                let mut selected = None;
                for root in &browser.roots {
                    if ui.button(&root.name).clicked() {
                        selected = Some(root.id);
                    }
                }
                if let Some(library) = selected {
                    browser.open(
                        &self.rt,
                        self.remote_port,
                        LibraryRequest::Browse {
                            path: MediaPath {
                                library,
                                parts: Vec::new(),
                            },
                            after: None,
                        },
                    );
                }
                if !browser.target.is_empty() && browser.error.is_none() && browser.roots.is_empty()
                {
                    ui.label("This device has no shared video folders.");
                }
            }
        });
        if let Some((target, port, path)) = play {
            self.play(target, port, path, ctx);
        }
    }

    /// Files dropped on the launcher and the devices that can receive them.
    fn files_card(&mut self, ui: &mut egui::Ui, ctx: &egui::Context, devices: &[Device]) {
        if self.outgoing.is_empty() {
            return;
        }
        let mut send_to = None;
        let mut clear = false;
        card(ui, "Send files", |ui| {
            let mut remove = None;
            for (i, path) in self.outgoing.iter().enumerate() {
                ui.horizontal(|ui| {
                    let name = path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| path.display().to_string());
                    let size = std::fs::metadata(path)
                        .map(|m| crate::transfer::size(m.len()))
                        .unwrap_or_default();
                    ui.label(name).on_hover_text(path.display().to_string());
                    ui.label(RichText::new(size).small().weak());
                    if ui.small_button("Remove").clicked() {
                        remove = Some(i);
                    }
                });
            }
            if let Some(i) = remove {
                self.outgoing.remove(i);
            }
            ui.label(
                RichText::new(
                    "Saved in the other computer's Downloads folder. Existing files are kept.",
                )
                .small()
                .weak(),
            );
            ui.horizontal_wrapped(|ui| {
                ui.label("Send to");
                let mut any = false;
                for d in devices {
                    if matches!(d.app, AppState::Ready | AppState::Busy) {
                        any = true;
                        let name = d.node.short_name();
                        if ui.button(name).clicked() {
                            send_to = Some((name.to_string(), name.to_string()));
                        }
                    }
                }
                let target = self.address.trim().to_string();
                if !target.is_empty() && ui.button(&target).clicked() {
                    send_to = Some((target.clone(), target));
                }
                if !any && self.address.trim().is_empty() {
                    ui.label(
                        RichText::new("no device is hosting; enter one under Other address").weak(),
                    );
                }
                if ui.button("Cancel").clicked() {
                    clear = true;
                }
            });
        });
        ui.add_space(8.0);
        if clear {
            self.outgoing.clear();
        } else if let Some((target, label)) = send_to {
            self.send_files(ctx, target, label);
        }
    }

    fn sessions_card(&mut self, ui: &mut egui::Ui) {
        if self.sessions.is_empty() {
            return;
        }
        let mut dismiss = None;
        card(ui, "Sessions", |ui| {
            if self
                .sessions
                .iter()
                .any(|session| session.mode == "Work / Game")
            {
                ui.label(RichText::new(
                    "Ctrl+Alt+G captures or releases the mouse, Ctrl+Alt+F toggles fullscreen, Ctrl+Alt+Q disconnects. \
                     Drop files on the session window to send them to the host.",
                ).small().weak());
            }
            for (i, s) in self.sessions.iter_mut().enumerate() {
                let running = s.proc.running();
                let status = s.proc.status();
                ui.horizontal(|ui| {
                    let color = if !running {
                        ui.visuals().weak_text_color()
                    } else if status.text == "Connected" {
                        green(ui)
                    } else {
                        amber(ui)
                    };
                    dot(ui, color);
                    ui.vertical(|ui| {
                        let state = match (&s.proc.exited, running) {
                            (Some(why), false) => why.clone(),
                            _ => status.text.clone(),
                        };
                        ui.label(RichText::new(format!("{} · {}", s.device, s.mode)).strong());
                        ui.label(RichText::new(state).small());
                        if running && !status.stats.is_empty() {
                            ui.label(RichText::new(&status.stats).small().weak());
                        }
                        if !status.files.is_empty() {
                            ui.label(RichText::new(&status.files).small().weak());
                        }
                    });
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if running {
                            if ui.button("Disconnect").clicked() {
                                s.proc.stop();
                            }
                        } else if ui.button("Dismiss").clicked() {
                            dismiss = Some(i);
                        }
                    });
                });
            }
        });
        if let Some(i) = dismiss {
            self.sessions.remove(i);
        }
        ui.add_space(8.0);
    }

    fn devices_card(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
        devices: &[Device],
        refreshing: bool,
        probe_port: Option<u16>,
    ) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("Your devices").strong().size(15.0));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add_enabled(!refreshing, egui::Button::new("Refresh"))
                    .clicked()
                {
                    self.refresh(ctx.clone(), true);
                }
                if refreshing {
                    ui.spinner();
                }
            });
        });
        egui::Frame::group(ui.style()).inner_margin(12.0).corner_radius(8.0).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.checkbox(&mut self.view_only, "View only")
                    .on_hover_text("Watch without sending keyboard or mouse input");
            });
            ui.horizontal_wrapped(|ui| {
                ui.label("Connect over");
                for route in Route::ALL {
                    let (label, hint) = match route {
                        Route::Auto => (
                            "Auto",
                            "Stream over your LAN when both devices are on it, otherwise over Tailscale",
                        ),
                        Route::Lan => (
                            "LAN only",
                            "Stream over your LAN. Fails instead of using Tailscale",
                        ),
                        Route::Tailscale => ("Tailscale only", "Always stream through Tailscale"),
                    };
                    ui.selectable_value(&mut self.route, route, label)
                        .on_hover_text(hint);
                }
            });
            ui.horizontal_wrapped(|ui| {
                port_setting(ui, "Remote port", &mut self.remote_port);
                let decoders = self.capabilities.as_ref().map_or(&[][..], |c| &c.decoders);
                codec_setting(ui, "Decoder", &mut self.decoder, decoders);
            });
            ui.separator();

            ui.label(RichText::new("Drop files on this window to send them to a device.").small().weak());
            if devices.is_empty() {
                ui.label(RichText::new("No other computers signed in to your tailnet yet. Phones and tablets pair from This computer.").weak());
            } else {
                let mut connect_to = None;
                egui::Grid::new("devices").num_columns(5).striped(true).spacing([16.0, 10.0]).show(ui, |ui| {
                    for title in ["Device", "System", "Network path", "App", ""] {
                        ui.label(RichText::new(title).small().weak());
                    }
                    ui.end_row();
                    for d in devices {
                        let n = &d.node;
                        ui.label(RichText::new(n.short_name()).strong())
                            .on_hover_text(n.ipv4().map(|i| i.to_string()).unwrap_or_default());
                        ui.label(&n.os);
                        if n.online {
                            match n.path() {
                                Path::Direct(_) => ui.label("Direct"),
                                Path::Relay(r) => ui
                                    .label(RichText::new(format!("Relay ({r})")).color(amber(ui)))
                                    .on_hover_text("Traffic goes through a Tailscale relay, which adds delay"),
                                Path::Unknown => ui.label("—"),
                            };
                        } else {
                            ui.label(RichText::new("Offline").weak());
                        }
                        let app = if n.online && probe_port != Some(self.remote_port) {
                            &AppState::Checking
                        } else {
                            &d.app
                        };
                        let (text, ready) = match app {
                            AppState::Checking => ("Checking…".to_string(), false),
                            AppState::Ready => ("Hosting".to_string(), true),
                            AppState::Busy => ("In a session".to_string(), false),
                            AppState::NotHosting => ("Not hosting".to_string(), false),
                            AppState::Refused(_) => ("Refused".to_string(), false),
                            AppState::Offline => (String::new(), false),
                        };
                        let label = if ready { RichText::new(text).color(green(ui)) } else { RichText::new(text).weak() };
                        let resp = ui.label(label);
                        if let AppState::Refused(why) = app {
                            resp.on_hover_text(why);
                        }
                        let hint = if ready {
                            "Open a session"
                        } else {
                            "Start hosting on that device and check the remote port"
                        };
                        if !n.online {
                            ui.label("");
                        } else if ui.add_enabled(ready, egui::Button::new("Connect")).on_hover_text(hint).clicked() {
                            connect_to = Some((n.short_name().to_string(), n.short_name().to_string()));
                        }
                        ui.end_row();
                    }
                });
                if let Some((target, label)) = connect_to {
                    self.connect(ctx, target, label);
                }
            }

            ui.separator();
            ui.horizontal(|ui| {
                ui.label("Other address");
                let edit = ui.add(
                    egui::TextEdit::singleline(&mut self.address)
                        .hint_text("Tailscale name or 100.x.y.z")
                        .desired_width(220.0),
                );
                let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                let target = self.address.trim().to_string();
                if (ui.add_enabled(!target.is_empty(), egui::Button::new("Connect")).clicked() || enter)
                    && !target.is_empty()
                {
                    self.connect(ctx, target.clone(), target);
                }
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
