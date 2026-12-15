//! The launcher's interactive terminal.
//!
//! - For the local computer, opens the OS's default shell directly in a local PTY.
//! - For a remote computer, connects to Computer Link's built-in host PTY over
//!   QUIC (Tailscale or saved LAN route) — no SSH server, password, or host key
//!   prompt required. If the peer is not hosting or runs an older version without
//!   built-in terminal support, automatically falls back to OpenSSH (`ssh`).
//!
//! Whenever the visible grid changes, egui_xterm resizes the terminal, and the
//! backend forwards the new size to the shell so both ends agree on columns and
//! rows. While the pane is hidden it keeps draining output at the last visible
//! grid size, so closing and opening it never reflows the screen.

use std::collections::HashMap;
use std::net::IpAddr;

use eframe::egui::{self, Key, KeyboardShortcut, Margin, Modifiers, RichText, Ui};
use egui_xterm::pty::{PtyBackend, PtyConfig};
use egui_xterm::{TerminalConfig, TerminalInput, TerminalIoError, TerminalRuntime, TerminalSize};

use super::theme;
use super::widgets::{self, Button, Icon, Kind};
use crate::lan::Route;
use crate::remote_terminal::{self, RemoteTerminal, Transport};
use crate::tailnet::{Node, is_tailnet_ip};

/// The terminal's font size before zooming, in points.
const FONT_SIZE: f32 = 13.0;
pub(super) const ZOOM_RANGE: std::ops::RangeInclusive<f32> = 0.6..=2.0;
pub(super) const ZOOM_STEP: f32 = 0.1;

const ZOOM_IN: [KeyboardShortcut; 2] = [
    KeyboardShortcut::new(Modifiers::COMMAND, Key::Equals),
    KeyboardShortcut::new(Modifiers::COMMAND, Key::Plus),
];
const ZOOM_OUT: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::Minus);
const ZOOM_RESET: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::Num0);

/// What the terminal pane should connect to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Target {
    pub(super) name: String,
    pub(super) kind: TargetKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum TargetKind {
    Local,
    Remote {
        device: String,
        port: u16,
        route: Route,
        ssh_ip: Option<IpAddr>,
    },
}

impl Target {
    fn key(&self) -> String {
        match &self.kind {
            TargetKind::Local => format!("local:{}", self.name),
            TargetKind::Remote { device, port, .. } => format!("remote:{device}:{port}"),
        }
    }

    fn ssh_ip(&self) -> Option<IpAddr> {
        match &self.kind {
            TargetKind::Local => None,
            TargetKind::Remote { ssh_ip, .. } => *ssh_ip,
        }
    }

    fn display_addr(&self) -> Option<String> {
        match &self.kind {
            TargetKind::Local => None,
            TargetKind::Remote { device, ssh_ip, .. } => ssh_ip
                .map(|ip| ip.to_string())
                .or_else(|| (device != &self.name).then(|| device.clone())),
        }
    }
}

enum Backend {
    Local(Box<PtyBackend>),
    Remote(RemoteTerminal),
}

impl Backend {
    fn try_wait(&mut self) -> Result<Option<u32>, TerminalIoError> {
        match self {
            Self::Local(pty) => pty.try_wait(),
            Self::Remote(remote) => remote.try_wait(),
        }
    }

    fn running(&mut self) -> bool {
        matches!(self.try_wait(), Ok(None))
    }

    fn transport_label(&self) -> String {
        match self {
            Self::Local(_) => "Local shell".to_owned(),
            Self::Remote(remote) => match remote.transport() {
                Transport::Connecting => "Connecting…".to_owned(),
                Transport::Host(via) => format!("Terminal ({via})"),
                Transport::Ssh => "SSH".to_owned(),
                Transport::Failed => "Disconnected".to_owned(),
            },
        }
    }

    fn is_ssh(&self) -> bool {
        matches!(self, Self::Remote(r) if r.transport() == Transport::Ssh)
    }

    fn failure(&self) -> Option<String> {
        match self {
            Self::Local(_) => None,
            Self::Remote(r) => r.failure(),
        }
    }
}

impl TerminalInput for Backend {
    fn poll_read(&mut self, buf: &mut [u8]) -> Result<usize, TerminalIoError> {
        match self {
            Self::Local(pty) => pty.poll_read(buf),
            Self::Remote(remote) => remote.poll_read(buf),
        }
    }

    fn write_bytes(&mut self, bytes: &[u8]) -> Result<(), TerminalIoError> {
        match self {
            Self::Local(pty) => pty.write_bytes(bytes),
            Self::Remote(remote) => remote.write_bytes(bytes),
        }
    }

    fn resize(&mut self, size: TerminalSize) -> Result<(), TerminalIoError> {
        match self {
            Self::Local(pty) => pty.resize(size),
            Self::Remote(remote) => remote.resize(size),
        }
    }

    fn is_closed(&self) -> bool {
        match self {
            Self::Local(pty) => pty.is_closed(),
            Self::Remote(remote) => remote.is_closed(),
        }
    }
}

pub(super) struct Pane {
    pub(super) open: bool,
    /// Font zoom, changed with Ctrl+= / Ctrl+- / Ctrl+0.
    pub(super) zoom: f32,
    /// The account to sign in as on each computer when using SSH fallback, by
    /// name. One without an entry leaves it to OpenSSH's configuration.
    pub(super) users: HashMap<String, String>,
    selected_key: Option<String>,
    error: Option<String>,
    session: Option<Session>,
}

impl Default for Pane {
    fn default() -> Self {
        Self {
            open: false,
            zoom: 1.0,
            users: HashMap::new(),
            selected_key: None,
            error: None,
            session: None,
        }
    }
}

struct Session {
    // Keep the destination visible even if the launcher selects another device.
    target: Target,
    terminal: TerminalRuntime<Backend>,
    focus: Option<egui::Id>,
    /// Focus the terminal when it is next shown, after a reconnect.
    want_focus: bool,
    /// The grid as last shown, which the hidden terminal keeps.
    grid: Option<Grid>,
    /// The latest PTY/transport error, shown until the terminal works again.
    error: Option<String>,
}

#[derive(Clone, Copy)]
struct Grid {
    cols: u16,
    rows: u16,
    cell: egui::Vec2,
}

impl Grid {
    /// Room that lays out to exactly this grid: half a cell of slack on each
    /// axis absorbs pixel snapping without fitting another column or row.
    fn room(self) -> egui::Vec2 {
        egui::vec2(
            (f32::from(self.cols) + 0.5) * self.cell.x,
            (f32::from(self.rows) + 0.5) * self.cell.y,
        )
    }
}

impl Pane {
    pub(super) fn new(open: bool, zoom: Option<f32>, users: HashMap<String, String>) -> Self {
        Self {
            open,
            users,
            zoom: zoom
                .filter(|z| z.is_finite())
                .map_or(1.0, |z| z.clamp(*ZOOM_RANGE.start(), *ZOOM_RANGE.end())),
            ..Self::default()
        }
    }

    fn user(&self, name: &str) -> Option<&str> {
        self.users
            .get(name)
            .map(|user| user.trim())
            .filter(|user| !user.is_empty())
    }

    /// Edits the SSH fallback account name. Enter connects with it.
    fn user_field(&mut self, ui: &mut Ui, rt: &tokio::runtime::Handle, target: &Target) {
        let name = target.name.as_str();
        let mut user = self.users.get(name).cloned().unwrap_or_default();
        let edit = ui
            .add(
                egui::TextEdit::singleline(&mut user)
                    .id_salt(("terminal_user", target.key()))
                    .hint_text("SSH user")
                    .margin(Margin::symmetric(8, 4))
                    .desired_width(100.0),
            )
            .on_hover_text(format!(
                "Optional account name for SSH fallback on {name} (not needed when {name} is \
                 hosting Computer Link). Press Enter to connect."
            ));
        if edit.changed() {
            if user.trim().is_empty() {
                self.users.remove(name);
            } else {
                self.users.insert(name.to_owned(), user);
            }
        }
        if edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
            self.connect(ui.ctx(), rt, target.clone());
            if let Some(session) = &mut self.session {
                session.want_focus = true;
            }
        }
    }

    pub(super) fn toggle(&mut self, ctx: &egui::Context) {
        self.open = !self.open;
        if !self.open
            && let Some(focus) = self.session.as_mut().and_then(|s| s.focus.take())
        {
            ctx.memory_mut(|m| m.surrender_focus(focus));
        }
    }

    pub(super) fn poll_hidden(&mut self, ui: &mut Ui) {
        if !self.open
            && let Some(session) = &mut self.session
        {
            // Keep draining the PTY at its last visible grid, so the remote
            // never sees a resize while the pane is hidden.
            let room = session.grid.map_or(egui::vec2(320.0, 400.0), Grid::room);
            let rect = egui::Rect::from_min_size(ui.cursor().min, room);
            let mut hidden = ui.new_child(
                egui::UiBuilder::new()
                    .id_salt("hidden_terminal")
                    .max_rect(rect)
                    .invisible(),
            );
            session.terminal.show(&mut hidden);
            session.note_io_error();
        }
    }

    pub(super) fn running(&mut self) -> bool {
        self.session.as_mut().is_some_and(Session::running)
    }

    pub(super) fn has_focus(&self, ctx: &egui::Context) -> bool {
        self.session
            .as_ref()
            .and_then(|s| s.focus)
            .is_some_and(|id| ctx.memory(|m| m.has_focus(id)))
    }

    pub(super) fn show(
        &mut self,
        ui: &mut Ui,
        rt: &tokio::runtime::Handle,
        target: Option<Target>,
    ) {
        let mut running = self.running();
        if let Some(target_ref) = target.as_ref() {
            let key = target_ref.key();
            if self.selected_key.replace(key).as_deref() != Some(target_ref.key().as_str())
                && !running
            {
                self.connect(ui.ctx(), rt, target_ref.clone());
                running = self.running();
            }
        }
        // Reconnect to the same computer, even after the selection moved on.
        let again = self
            .session
            .as_ref()
            .map(|s| s.target.clone())
            .or_else(|| target.clone());

        let height = ui.available_height();
        widgets::card(ui, Some(height), |ui| {
            let inline_controls = ui.available_width() >= 480.0;
            widgets::card_header(
                ui,
                Some(Icon::Terminal),
                "Terminal",
                |ui| {
                    if ui
                        .add(Button::new("Close").kind(Kind::Ghost).height(26.0))
                        .on_hover_text("Close the terminal and return to the device view")
                        .clicked()
                    {
                        self.toggle(ui.ctx());
                    }
                    if inline_controls {
                        self.session_controls(ui, rt, running, again.as_ref());
                    }
                },
                |_| {},
            );
            if !inline_controls {
                egui::Frame::new()
                    .inner_margin(egui::Margin::symmetric(14, 6))
                    .show(ui, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = egui::vec2(6.0, 4.0);
                            self.session_controls(ui, rt, running, again.as_ref());
                        });
                    });
                widgets::rule(ui);
            }
            if !self.open {
                return;
            }
            let Some(session) = &mut self.session else {
                self.status(ui, target.as_ref());
                return;
            };
            // Enter in a finished session starts it again, as terminals that
            // keep their window after the shell exits usually offer. Checked
            // first, so the key never reaches the finished shell.
            if !running
                && let Some(again_target) = &again
                && session
                    .focus
                    .is_some_and(|id| ui.ctx().memory(|m| m.has_focus(id)))
                && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter))
            {
                self.connect(ui.ctx(), rt, again_target.clone());
            }
            if let Some(session) = &mut self.session {
                session.show(ui, &mut self.zoom);
            }
        });
    }

    fn connect(&mut self, ctx: &egui::Context, rt: &tokio::runtime::Handle, target: Target) {
        self.error = None;
        // Keep focus in the terminal across a reconnect.
        let focused = self.has_focus(ctx);
        let user = self.user(&target.name).map(str::to_owned);
        self.session = match Session::start(ctx, rt, target.clone(), user.as_deref(), self.zoom) {
            Ok(session) => Some(session),
            Err(error) => {
                log::warn!("could not start terminal for {}: {error:#}", target.name);
                self.error = Some(format!(
                    "Could not start terminal for {}. {error:#}",
                    target.name
                ));
                None
            }
        };
        if focused && let Some(session) = &mut self.session {
            session.want_focus = true;
        }
        ctx.request_repaint();
    }

    fn session_controls(
        &mut self,
        ui: &mut Ui,
        rt: &tokio::runtime::Handle,
        running: bool,
        again: Option<&Target>,
    ) {
        if running {
            if ui
                .add(Button::new("Disconnect").kind(Kind::Danger).height(26.0))
                .on_hover_text("End this terminal session")
                .clicked()
            {
                self.session = None;
            }
        } else {
            if self.session.is_some()
                && ui
                    .add(Button::new("Clear").kind(Kind::Ghost).height(26.0))
                    .on_hover_text("Clear this finished terminal session")
                    .clicked()
            {
                self.session = None;
            }
            if let Some(again_target) = again {
                let label = if self.session.is_some() {
                    "Reconnect"
                } else {
                    "Connect"
                };
                if ui
                    .add(Button::new(label).height(26.0))
                    .on_hover_text(format!("Open a terminal on {}", again_target.name))
                    .clicked()
                {
                    self.connect(ui.ctx(), rt, again_target.clone());
                }
            }
        }
        // Optional SSH fallback user name, only for remote targets with an SSH IP.
        if !running
            && let Some(again_target) = again
            && again_target.ssh_ip().is_some()
        {
            self.user_field(ui, rt, again_target);
        }
    }

    fn status(&self, ui: &mut Ui, target: Option<&Target>) {
        egui::ScrollArea::vertical()
            .id_salt("terminal_status")
            .auto_shrink([false, true])
            .show(ui, |ui| {
                egui::Frame::new().inner_margin(14.0).show(ui, |ui| {
                    if let Some(error) = &self.error {
                        ui.add(egui::Label::new(RichText::new(error).color(theme::RED)).wrap());
                    } else if target.is_some() {
                        ui.add(
                            egui::Label::new(
                                RichText::new(
                                    "Terminal disconnected. Click Connect to start a shell.",
                                )
                                .color(theme::MUTED),
                            )
                            .wrap(),
                        );
                    } else {
                        ui.add(
                            egui::Label::new(
                                RichText::new("Select a computer to open a terminal.")
                                    .color(theme::MUTED),
                            )
                            .wrap(),
                        );
                    }
                });
            });
    }
}

impl Session {
    fn start(
        ctx: &egui::Context,
        rt: &tokio::runtime::Handle,
        target: Target,
        user: Option<&str>,
        zoom: f32,
    ) -> anyhow::Result<Self> {
        let ctx_repaint = ctx.clone();
        let config = TerminalConfig {
            font_size: FONT_SIZE,
            zoom_factor: zoom,
            idle_poll_interval_ms: 0,
            osc52_write_enabled: false,
            ..TerminalConfig::default()
        };
        let initial_size = TerminalSize::new(80, 24);
        let backend = match &target.kind {
            TargetKind::Local => {
                let pty = PtyBackend::spawn_with_repaint(
                    remote_terminal::local_shell_config(initial_size.cols, initial_size.rows),
                    Box::new(move || ctx_repaint.request_repaint()),
                )?;
                Backend::Local(Box::new(pty))
            }
            TargetKind::Remote {
                device,
                port,
                route,
                ssh_ip,
            } => {
                let ssh_fallback = ssh_ip.map(|ip| ssh_config(ip, user));
                let remote = RemoteTerminal::connect(
                    rt,
                    device.clone(),
                    *port,
                    *route,
                    initial_size,
                    ssh_fallback,
                    move || ctx_repaint.request_repaint(),
                );
                Backend::Remote(remote)
            }
        };
        Ok(Self {
            target,
            terminal: TerminalRuntime::with_config(backend, config),
            focus: None,
            want_focus: false,
            grid: None,
            error: None,
        })
    }

    /// Whether the shell or connection is still active.
    fn running(&mut self) -> bool {
        self.terminal.input_mut().running()
    }

    fn note_io_error(&mut self) {
        if let Some(failure) = self.terminal.input().failure() {
            if self.error.as_ref() != Some(&failure) {
                log::warn!("terminal to {}: {failure}", self.target.name);
            }
            self.error = Some(failure);
            return;
        }
        // Once the shell has exited, writes fail as expected; its exit code says why.
        if let Some(error) = self.terminal.take_io_error()
            && self.running()
        {
            let error = error.to_string();
            if self.error.as_ref() != Some(&error) {
                log::warn!("terminal to {}: {error}", self.target.name);
            }
            self.error = Some(error);
        }
    }

    fn show(&mut self, ui: &mut Ui, zoom: &mut f32) {
        let focused = self
            .focus
            .is_some_and(|id| ui.ctx().memory(|m| m.has_focus(id)));
        if focused {
            // Before the terminal reads the keys, and before egui would zoom
            // the whole window with the same shortcuts.
            let wanted = ui.input_mut(|i| {
                if ZOOM_IN.iter().any(|s| i.consume_shortcut(s)) {
                    Some(*zoom + ZOOM_STEP)
                } else if i.consume_shortcut(&ZOOM_OUT) {
                    Some(*zoom - ZOOM_STEP)
                } else if i.consume_shortcut(&ZOOM_RESET) {
                    Some(1.0)
                } else {
                    None
                }
            });
            if let Some(wanted) = wanted {
                *zoom =
                    ((wanted * 10.0).round() / 10.0).clamp(*ZOOM_RANGE.start(), *ZOOM_RANGE.end());
            }
        }
        self.terminal.config_mut().zoom_factor = *zoom;

        egui::Frame::new()
            .inner_margin(Margin::symmetric(14, 7))
            .show(ui, |ui| {
                let transport = self.terminal.input().transport_label();
                let is_ssh = self.terminal.input().is_ssh();
                let wait = self.terminal.input_mut().try_wait();
                let status = match &wait {
                    Ok(Some(code)) => format!("{transport} exited ({code}) · Enter to reconnect"),
                    Ok(None) => transport,
                    Err(error) => error.to_string(),
                };
                let mut label = format!("{status} · {}", self.target.name);
                if let Some(addr) = self.target.display_addr() {
                    label.push_str(&format!(" · {addr}"));
                }
                if let Some(grid) = self.grid {
                    label.push_str(&format!(" · {}×{}", grid.cols, grid.rows));
                }
                if (*zoom - 1.0).abs() > f32::EPSILON {
                    label.push_str(&format!(" · {:.0}%", *zoom * 100.0));
                }
                let mut text = RichText::new(&label)
                    .font(theme::mono(11.5))
                    .color(theme::MUTED);
                let zoom_hint = if cfg!(target_os = "macos") {
                    "Cmd+= and Cmd+- change the font size, Cmd+0 resets it."
                } else {
                    "Ctrl+= and Ctrl+- change the font size, Ctrl+0 resets it."
                };
                // ssh's own code for failing before the shell ran.
                let failed_ssh = is_ssh && matches!(wait, Ok(Some(255)));
                let help = if failed_ssh {
                    "\nComputer Link hosting wasn't reachable, so Terminal fell back to SSH. \
                     Start Computer Link hosting on that computer (or enable its SSH server and \
                     set the SSH user name above)."
                } else {
                    ""
                };
                let mut hover = format!(
                    "{label}{help}\nThe shell gets this terminal's size, \
                     so full-screen programs fit it exactly.\n\
                     {zoom_hint}"
                );
                if let Some(error) = &self.error {
                    text = RichText::new(format!("{label} · {error}"))
                        .font(theme::mono(11.5))
                        .color(theme::RED);
                    hover = format!("{error}\n{hover}");
                }
                ui.add(egui::Label::new(text).truncate())
                    .on_hover_text(hover);
            });
        egui::Frame::new()
            .inner_margin(6.0)
            .fill(theme::BG)
            .corner_radius(egui::CornerRadius {
                nw: 0,
                ne: 0,
                sw: 11,
                se: 11,
            })
            .stroke(if focused {
                egui::Stroke::new(1.5, theme::ACCENT)
            } else {
                egui::Stroke::NONE
            })
            .show(ui, |ui| {
                let shown = self.terminal.show(ui);
                if self.want_focus {
                    self.want_focus = false;
                    shown.response.request_focus();
                }
                self.focus = Some(shown.response.id);
                self.grid = Some(Grid {
                    cols: shown.cols,
                    rows: shown.rows,
                    cell: shown.cell_size,
                });
            });
        self.note_io_error();
    }
}

/// Whether the launcher can open a terminal to this device (local shell,
/// built-in Computer Link host PTY over Tailscale/LAN, or SSH fallback).
pub(super) fn can_open(device: &super::Device) -> bool {
    device.node.is_self
        || (device.node.online && terminal_ip(&device.node).is_some())
        || matches!(device.app, super::AppState::Ready | super::AppState::Busy)
        || device.lan.is_some()
}

pub(super) fn terminal_ip(node: &Node) -> Option<IpAddr> {
    node.ipv4()
        .into_iter()
        .chain(node.tailscale_ips.iter().copied())
        .find(|&ip| is_tailnet_ip(ip))
}

fn ssh_config(ip: IpAddr, user: Option<&str>) -> PtyConfig {
    let ip = ip.to_string();
    let mut args: Vec<_> = [
        "-tt",
        "-a",
        "-x",
        "-e",
        "none",
        // Asks in the terminal before trusting a computer ssh hasn't met, and
        // refuses one whose key changed. Set here so that the user's own
        // configuration can't turn the check off.
        "-oStrictHostKeyChecking=ask",
        "-oConnectTimeout=10",
        // Notice a computer that went away instead of freezing the terminal
        // until TCP gives up, which can take many minutes.
        "-oServerAliveInterval=15",
        "-oServerAliveCountMax=3",
        "-oClearAllForwardings=yes",
        "-oControlPath=none",
        "-oForkAfterAuthentication=no",
        "-oPermitLocalCommand=no",
        "-oTunnel=no",
        "-oProxyCommand=none",
        "-oProxyJump=none",
        "-oRemoteCommand=none",
    ]
    .map(str::to_owned)
    .into();
    args.push(format!("-oHostName={ip}"));
    if let Some(user) = user {
        args.extend(["-l".to_owned(), user.to_owned()]);
    }
    args.extend(["--".to_owned(), ip]);
    PtyConfig {
        shell: Some("ssh".into()),
        args,
        env: vec![("SSH_ASKPASS_REQUIRE".into(), "never".into())],
        // Replaced by the real grid on the first frame, before ssh opens the
        // remote PTY (that waits for the connection and any password).
        initial_size: TerminalSize::new(80, 24),
        ..PtyConfig::default()
    }
}

#[cfg(test)]
mod tests {
    use super::super::{AppState, Device};
    use super::*;

    #[test]
    fn can_open_allows_online_hosting_lan_and_self_devices() {
        let online = Device {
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
        };
        assert!(can_open(&online));

        // Reachable over LAN/host even if Tailscale reports offline.
        let mut lan_hosting = online.clone();
        lan_hosting.node.online = false;
        assert!(can_open(&lan_hosting));

        // Offline and not hosting -> cannot open.
        let mut offline = online.clone();
        offline.node.online = false;
        offline.app = AppState::Offline;
        assert!(!can_open(&offline));

        // No tailnet IP and not hosting -> cannot open.
        let mut no_ip = online.clone();
        no_ip.node.tailscale_ips.clear();
        no_ip.app = AppState::NotHosting;
        assert!(!can_open(&no_ip));

        // Local computer is always openable.
        let mut local = offline;
        local.node.is_self = true;
        assert!(can_open(&local));
    }

    #[test]
    fn hidden_room_lays_out_to_the_same_grid() {
        for (cell, cols, rows) in [
            (egui::vec2(8.0, 16.0), 80, 24),
            (egui::vec2(7.5, 15.5), 41, 47),
        ] {
            let grid = Grid { cols, rows, cell };
            let room = grid.room();
            // egui_xterm fits floor(room / cell) cells, after snapping the
            // edges inward by up to a pixel.
            for snap in [0.0, 1.0] {
                assert_eq!(((room.x - snap) / cell.x).floor() as u16, cols);
                assert_eq!(((room.y - snap) / cell.y).floor() as u16, rows);
            }
        }
    }

    #[test]
    fn ssh_keeps_the_connection_checked() {
        let config = ssh_config("100.64.0.1".parse().unwrap(), None);
        assert!(config.args.iter().any(|a| a == "-oServerAliveInterval=15"));
        assert_eq!(config.args.last().map(String::as_str), Some("100.64.0.1"));
        // Without a chosen account, OpenSSH's own configuration decides.
        assert!(!config.args.iter().any(|a| a == "-l"));
    }

    #[test]
    fn a_first_connection_can_accept_the_host_key() {
        // `yes` refused every computer ssh hadn't met, with no way to accept
        // it from here. `ask` still refuses a key that changed.
        let config = ssh_config("100.64.0.1".parse().unwrap(), None);
        let checking: Vec<_> = config
            .args
            .iter()
            .filter(|a| a.contains("StrictHostKeyChecking"))
            .collect();
        assert_eq!(checking, ["-oStrictHostKeyChecking=ask"]);
    }

    #[test]
    fn ssh_signs_in_as_the_chosen_account() {
        let config = ssh_config("100.64.0.1".parse().unwrap(), Some("wong remote box"));
        let at = config.args.iter().position(|a| a == "-l").unwrap();
        assert_eq!(config.args[at + 1], "wong remote box");
        assert_eq!(config.args[at + 2], "--");
    }

    #[test]
    fn accounts_are_kept_for_each_computer() {
        let saved = HashMap::from([
            ("room-pc".to_owned(), " wong remote box ".to_owned()),
            ("rbn".to_owned(), "  ".to_owned()),
        ]);
        let pane = Pane::new(false, None, saved);
        assert_eq!(pane.user("room-pc"), Some("wong remote box"));
        assert_eq!(pane.user("rbn"), None);
        assert_eq!(pane.user("other"), None);
    }
}
