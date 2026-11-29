//! The launcher window: host this computer, browse your devices, start sessions.
//!
//! Hosting and each remote session run as child `ord` processes. A process can
//! only own one windowing event loop, and keeping sessions separate means one
//! crashing never takes the launcher (or other sessions) down with it.

use std::collections::VecDeque;
use std::io::{BufRead, BufReader, Read};
use std::net::SocketAddr;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use eframe::egui::{self, Color32, RichText};

use crate::profile::Profile;
use crate::tailnet::{self, Node, Path};
use crate::{client, media, net, proto};

const REFRESH_EVERY: Duration = Duration::from_secs(15);
const LOG_LINES: usize = 500;

pub fn run() -> Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Open Remote Desktop")
            .with_app_id("open-remote-desktop")
            .with_inner_size([820.0, 640.0])
            .with_min_inner_size([560.0, 420.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Open Remote Desktop",
        options,
        Box::new(|cc| Ok(Box::new(Gui::new(cc)?))),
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
    error: Option<String>,
}

impl Proc {
    fn spawn(
        args: &[String],
        label: String,
        log: Log,
        ctx: egui::Context,
        interpret: fn(&mut Status, &str),
    ) -> Result<Self> {
        let exe = std::env::current_exe().context("cannot find the ord program")?;
        let mut child = Command::new(exe)
            .args(args)
            .env(
                "RUST_LOG",
                std::env::var("RUST_LOG").unwrap_or_else(|_| "ord=info".into()),
            )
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

fn interpret_host(s: &mut Status, msg: &str) {
    if msg.starts_with("Hosting ") || msg.ends_with(" disconnected") {
        s.text = "Waiting for one of your devices".into();
    } else if let Some((who, rest)) = msg.split_once(" connected, ") {
        let device = who.split(" (").next().unwrap_or(who);
        s.text = format!(
            "{device} is connected ({})",
            rest.trim_end_matches(" profile")
        );
    } else if let Some(rest) = msg.strip_prefix("streaming ") {
        s.stats = rest.to_string();
    } else if msg.starts_with("refused ") {
        s.stats = msg.to_string();
    }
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
    }
}

struct Session {
    device: String,
    profile: Profile,
    proc: Proc,
}

struct Gui {
    rt: tokio::runtime::Runtime,
    tailnet: Arc<Mutex<Tailnet>>,
    last_refresh: Option<Instant>,
    profile: Profile,
    view_only: bool,
    address: String,
    encoders: Vec<String>,
    encoder: String,
    host: Option<Proc>,
    sessions: Vec<Session>,
    log: Log,
    show_log: bool,
    notice: Option<String>,
}

const AUTO: &str = "Automatic";

impl Gui {
    fn new(cc: &eframe::CreationContext<'_>) -> Result<Self> {
        let mut style = (*cc.egui_ctx.global_style()).clone();
        style.spacing.item_spacing = egui::vec2(8.0, 8.0);
        style.spacing.button_padding = egui::vec2(10.0, 5.0);
        cc.egui_ctx.set_global_style(style);

        let encoders = match media::init() {
            Ok(()) => media::encoder_candidates()
                .into_iter()
                .map(String::from)
                .collect(),
            Err(_) => Vec::new(),
        };
        let stored = |key: &str| cc.storage.and_then(|s| s.get_string(key));
        let profile = match stored("profile").as_deref() {
            Some("game") => Profile::Game,
            Some("video") => Profile::Video,
            _ => Profile::Work,
        };
        let encoder = stored("encoder")
            .filter(|e| encoders.contains(e))
            .unwrap_or_else(|| AUTO.into());

        let gui = Self {
            rt: tokio::runtime::Runtime::new()?,
            tailnet: Arc::default(),
            last_refresh: None,
            profile,
            view_only: stored("view_only").as_deref() == Some("true"),
            address: String::new(),
            encoders,
            encoder,
            host: None,
            sessions: Vec::new(),
            log: Arc::default(),
            show_log: false,
            notice: None,
        };
        gui.refresh(cc.egui_ctx.clone());
        Ok(gui)
    }

    /// Reloads the device list from Tailscale and asks each online device
    /// whether it is hosting.
    fn refresh(&self, ctx: egui::Context) {
        let state = self.tailnet.clone();
        {
            let mut s = state.lock().unwrap();
            if s.refreshing {
                return;
            }
            s.refreshing = true;
        }
        self.rt.spawn(async move {
            let status = tokio::task::spawn_blocking(tailnet::status).await;
            let status = match status {
                Ok(Ok(s)) => s,
                Ok(Err(e)) => return finish(&state, &ctx, |t| t.error = Some(format!("{e:#}"))),
                Err(e) => return finish(&state, &ctx, |t| t.error = Some(e.to_string())),
            };
            let me = status.self_node.clone();
            let mut devices: Vec<Device> = status
                .peers()
                .filter(|p| p.user_id == me.user_id && p.tags.as_ref().is_none_or(|t| t.is_empty()))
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
                        let addr = SocketAddr::new(ip, proto::DEFAULT_PORT);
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

    fn start_host(&mut self, ctx: &egui::Context) {
        let mut args = vec!["host".to_string()];
        if self.encoder != AUTO {
            args.extend(["--encoder".into(), self.encoder.clone()]);
        }
        match Proc::spawn(
            &args,
            "host".into(),
            self.log.clone(),
            ctx.clone(),
            interpret_host,
        ) {
            Ok(p) => {
                p.status.lock().unwrap().text = "Starting…".into();
                self.host = Some(p);
            }
            Err(e) => self.notice = Some(format!("{e:#}")),
        }
    }

    fn connect(&mut self, ctx: &egui::Context, target: String, label: String) {
        let mut args = vec![
            "connect".to_string(),
            target,
            "--profile".into(),
            self.profile.to_string(),
        ];
        if self.view_only {
            args.push("--view-only".into());
        }
        match Proc::spawn(
            &args,
            label.clone(),
            self.log.clone(),
            ctx.clone(),
            interpret_session,
        ) {
            Ok(p) => {
                p.status.lock().unwrap().text = "Connecting…".into();
                self.sessions.push(Session {
                    device: label,
                    profile: self.profile,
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

impl eframe::App for Gui {
    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        storage.set_string("profile", self.profile.to_string());
        storage.set_string("view_only", self.view_only.to_string());
        storage.set_string("encoder", self.encoder.clone());
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        if self
            .last_refresh
            .is_none_or(|t| t.elapsed() > REFRESH_EVERY)
        {
            self.last_refresh = Some(Instant::now());
            self.refresh(ctx.clone());
        }
        // Keep child-process state and timers current even when idle.
        ctx.request_repaint_after(Duration::from_secs(1));

        let tailnet = {
            let t = self.tailnet.lock().unwrap();
            (
                t.me.clone(),
                t.error.clone(),
                t.devices.clone(),
                t.refreshing,
            )
        };
        let (me, ts_error, devices, refreshing) = tailnet;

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

        egui::CentralPanel::default().show(ui, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| {
                self.host_card(ui, &ctx);
                ui.add_space(8.0);
                self.sessions_card(ui);
                self.devices_card(ui, &ctx, &devices, refreshing);
            });
        });
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        if let Some(h) = &mut self.host {
            h.stop();
        }
        for s in &mut self.sessions {
            s.proc.stop();
        }
        // Give children a moment to say goodbye before the launcher exits.
        std::thread::sleep(Duration::from_millis(300));
    }
}

impl Gui {
    fn host_card(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        let hosting = self.host.as_mut().is_some_and(Proc::running);
        card(ui, "This computer", |ui| {
            ui.horizontal(|ui| {
                let (color, text, detail) = match &self.host {
                    Some(h) if hosting => {
                        let s = h.status();
                        let color = if s.text.contains(" is connected") {
                            green(ui)
                        } else {
                            amber(ui)
                        };
                        (color, s.text, s.stats)
                    }
                    Some(h) => (
                        ui.visuals().error_fg_color,
                        "Hosting stopped".to_string(),
                        h.exited.clone().unwrap_or_default(),
                    ),
                    None => (
                        ui.visuals().weak_text_color(),
                        "Not hosting".to_string(),
                        String::new(),
                    ),
                };
                dot(ui, color);
                ui.vertical(|ui| {
                    ui.label(RichText::new(text).strong());
                    let hint = if detail.is_empty() && !hosting {
                        "Start hosting to let your other devices see and control this screen."
                            .to_string()
                    } else {
                        detail
                    };
                    ui.label(RichText::new(hint).small().weak());
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if hosting {
                        if ui.button("Stop hosting").clicked() {
                            if let Some(h) = &mut self.host {
                                h.stop();
                            }
                            self.host = None;
                        }
                    } else if ui.button(RichText::new("Start hosting").strong()).clicked() {
                        self.start_host(ctx);
                    }
                    ui.add_enabled_ui(!hosting, |ui| {
                        egui::ComboBox::from_id_salt("encoder")
                            .selected_text(&self.encoder)
                            .show_ui(ui, |ui| {
                                ui.selectable_value(&mut self.encoder, AUTO.to_string(), AUTO);
                                for e in &self.encoders {
                                    ui.selectable_value(&mut self.encoder, e.clone(), e);
                                }
                            })
                            .response
                            .on_hover_text(
                                "Video encoder. Automatic tries hardware encoders first.",
                            );
                    });
                });
            });
        });
    }

    fn sessions_card(&mut self, ui: &mut egui::Ui) {
        if self.sessions.is_empty() {
            return;
        }
        let mut dismiss = None;
        card(ui, "Sessions", |ui| {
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
                        ui.label(RichText::new(format!("{} · {}", s.device, s.profile)).strong());
                        ui.label(RichText::new(state).small());
                        if running && !status.stats.is_empty() {
                            ui.label(RichText::new(&status.stats).small().weak());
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
    ) {
        ui.horizontal(|ui| {
            ui.label(RichText::new("Your devices").strong().size(15.0));
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add_enabled(!refreshing, egui::Button::new("Refresh"))
                    .clicked()
                {
                    self.last_refresh = Some(Instant::now());
                    self.refresh(ctx.clone());
                }
                if refreshing {
                    ui.spinner();
                }
            });
        });
        egui::Frame::group(ui.style()).inner_margin(12.0).corner_radius(8.0).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal_wrapped(|ui| {
                ui.label("Connect as");
                for (p, hint) in [
                    (Profile::Work, "30 fps, sharp text, light on bandwidth"),
                    (Profile::Game, "60 fps, lowest delay, captures the mouse on click"),
                    (Profile::Video, "60 fps, smooth playback with a short buffer"),
                ] {
                    let name = match p {
                        Profile::Work => "Work",
                        Profile::Game => "Game",
                        Profile::Video => "Video",
                    };
                    ui.selectable_value(&mut self.profile, p, name).on_hover_text(hint);
                }
                ui.separator();
                ui.checkbox(&mut self.view_only, "View only")
                    .on_hover_text("Watch without sending keyboard or mouse input");
            });
            ui.separator();

            if devices.is_empty() {
                ui.label(RichText::new("No other devices signed in to your tailnet yet.").weak());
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
                        let (text, ready) = match &d.app {
                            AppState::Checking => ("Checking…".to_string(), false),
                            AppState::Ready => ("Hosting".to_string(), true),
                            AppState::Busy => ("In a session".to_string(), false),
                            AppState::NotHosting => ("Not hosting".to_string(), false),
                            AppState::Refused(_) => ("Refused".to_string(), false),
                            AppState::Offline => (String::new(), false),
                        };
                        let label = if ready { RichText::new(text).color(green(ui)) } else { RichText::new(text).weak() };
                        let resp = ui.label(label);
                        if let AppState::Refused(why) = &d.app {
                            resp.on_hover_text(why);
                        }
                        let hint = if ready {
                            "Open a session"
                        } else {
                            "Start hosting on that device first"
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

    #[test]
    fn host_status() {
        let mut s = Status::default();
        interpret_host(&mut s, "room-pc (me@example.com) connected, game profile");
        assert_eq!(s.text, "room-pc is connected (game)");
        interpret_host(&mut s, "room-pc disconnected");
        assert_eq!(s.text, "Waiting for one of your devices");
    }
}
