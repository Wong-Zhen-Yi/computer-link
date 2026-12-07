//! The launcher's interactive OpenSSH terminal.
//!
//! The terminal runs `ssh` in a local PTY. Whenever the visible grid changes,
//! egui_xterm resizes that PTY, and ssh passes the new size to the remote
//! shell as a window-change request, so both ends agree on columns and rows.
//! The grid is only ever resized from the visible layout: while the pane is
//! hidden it keeps draining output at exactly the last visible grid size, so
//! hiding and showing it never reflows the remote screen.

use std::net::IpAddr;

use eframe::egui::{
    self, FontFamily, FontId, Key, KeyboardShortcut, Margin, Modifiers, RichText, Ui,
};
use egui_xterm::pty::{PtyBackend, PtyConfig};
use egui_xterm::{TerminalConfig, TerminalRuntime, TerminalSize};

use super::theme;
use super::widgets::{self, Button, Icon, Kind};
use crate::tailnet::{Node, is_tailnet_ip};

/// The terminal's font size before zooming, in points.
const FONT_SIZE: f32 = 13.0;
const ZOOM_RANGE: std::ops::RangeInclusive<f32> = 0.6..=2.0;
const ZOOM_STEP: f32 = 0.1;
/// Horizontal space the card border and padding take around the grid.
const CHROME_WIDTH: f32 = 20.0;
/// Columns the sidebar opens wide enough for, room permitting. Narrower
/// than this, shell prompts and command output start wrapping.
pub(super) const COMFORTABLE_COLUMNS: u16 = 80;

const ZOOM_IN: [KeyboardShortcut; 2] = [
    KeyboardShortcut::new(Modifiers::COMMAND, Key::Equals),
    KeyboardShortcut::new(Modifiers::COMMAND, Key::Plus),
];
const ZOOM_OUT: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::Minus);
const ZOOM_RESET: KeyboardShortcut = KeyboardShortcut::new(Modifiers::COMMAND, Key::Num0);

pub(super) struct Pane {
    pub(super) open: bool,
    /// Whether the terminal fills the workspace instead of a sidebar.
    pub(super) expanded: bool,
    /// Font zoom, changed with Ctrl+= / Ctrl+- / Ctrl+0.
    pub(super) zoom: f32,
    selected_ip: Option<IpAddr>,
    error: Option<String>,
    session: Option<Session>,
}

impl Default for Pane {
    fn default() -> Self {
        Self {
            open: false,
            expanded: false,
            zoom: 1.0,
            selected_ip: None,
            error: None,
            session: None,
        }
    }
}

struct Session {
    // Keep the destination visible even if the launcher selects another device.
    name: String,
    ip: IpAddr,
    terminal: TerminalRuntime<PtyBackend>,
    focus: Option<egui::Id>,
    /// Focus the terminal when it is next shown, after a reconnect.
    want_focus: bool,
    /// The grid as last shown, which the hidden terminal keeps.
    grid: Option<Grid>,
    /// The latest PTY error, shown until the terminal works again.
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
    pub(super) fn new(open: bool, zoom: Option<f32>) -> Self {
        Self {
            open,
            zoom: zoom
                .filter(|z| z.is_finite())
                .map_or(1.0, |z| z.clamp(*ZOOM_RANGE.start(), *ZOOM_RANGE.end())),
            ..Self::default()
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

    /// The sidebar width that shows `cols` columns at the current zoom.
    pub(super) fn width_for(&self, ctx: &egui::Context, cols: u16) -> f32 {
        let font = FontId::new(FONT_SIZE * self.zoom, FontFamily::Monospace);
        let cell = ctx.fonts_mut(|f| f.glyph_width(&font, 'M'));
        f32::from(cols) * cell.ceil() + CHROME_WIDTH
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

    pub(super) fn show(&mut self, ui: &mut Ui, node: Option<&Node>) {
        let target = node
            .filter(|node| node.online)
            .and_then(|node| terminal_ip(node).map(|ip| (node.short_name(), ip)));
        let mut running = self.running();
        if let Some((name, ip)) = target
            && self.selected_ip.replace(ip) != Some(ip)
            && !running
        {
            self.connect(ui.ctx(), name, ip);
            running = self.running();
        }
        // Reconnect to the same computer, even after the selection moved on.
        let again = self
            .session
            .as_ref()
            .map(|s| (s.name.clone(), s.ip))
            .or_else(|| target.map(|(name, ip)| (name.to_owned(), ip)));

        let height = ui.available_height();
        widgets::card(ui, Some(height), |ui| {
            widgets::card_header(
                ui,
                Some(Icon::Terminal),
                "Terminal",
                |ui| {
                    if ui
                        .add(Button::icon_only(Icon::Close, "Hide terminal sidebar").height(26.0))
                        .clicked()
                    {
                        self.toggle(ui.ctx());
                    }
                    let (label, hint) = if self.expanded {
                        ("Dock", "Put the terminal back in the sidebar")
                    } else {
                        ("Expand", "Give the terminal the whole workspace")
                    };
                    if ui
                        .add(Button::new(label).kind(Kind::Ghost).height(26.0))
                        .on_hover_text(hint)
                        .clicked()
                    {
                        self.expanded = !self.expanded;
                    }
                    if running {
                        if ui
                            .add(Button::new("Disconnect").kind(Kind::Danger).height(26.0))
                            .clicked()
                        {
                            self.session = None;
                        }
                    } else {
                        if self.session.is_some()
                            && ui
                                .add(Button::new("Clear").kind(Kind::Ghost).height(26.0))
                                .clicked()
                        {
                            self.session = None;
                        }
                        if let Some((name, ip)) = &again {
                            let label = if self.session.is_some() {
                                "Reconnect"
                            } else {
                                "Connect SSH"
                            };
                            if ui
                                .add(Button::new(label).height(26.0))
                                .on_hover_text(format!("Open SSH to {name} ({ip})"))
                                .clicked()
                            {
                                self.connect(ui.ctx(), name, *ip);
                            }
                        }
                    }
                },
                |_| {},
            );
            if !self.open {
                return;
            }
            let Some(session) = &mut self.session else {
                self.status(ui, target);
                return;
            };
            // Enter in a finished session starts it again, as terminals that
            // keep their window after the shell exits usually offer. Checked
            // first, so the key never reaches the finished ssh.
            if !running
                && let Some((name, ip)) = &again
                && session
                    .focus
                    .is_some_and(|id| ui.ctx().memory(|m| m.has_focus(id)))
                && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Enter))
            {
                self.connect(ui.ctx(), name, *ip);
            }
            if let Some(session) = &mut self.session {
                session.show(ui, &mut self.zoom);
            }
        });
    }

    fn connect(&mut self, ctx: &egui::Context, name: &str, ip: IpAddr) {
        self.error = None;
        // Keep focus in the terminal across a reconnect.
        let focused = self.has_focus(ctx);
        self.session = match Session::start(ctx, name, ip, self.zoom) {
            Ok(session) => Some(session),
            Err(error) => {
                log::warn!("could not start SSH to {name} ({ip}): {error:#}");
                self.error = Some(format!("Could not start SSH to {name}. {error:#}"));
                None
            }
        };
        if focused && let Some(session) = &mut self.session {
            session.want_focus = true;
        }
        ctx.request_repaint();
    }

    fn status(&self, ui: &mut Ui, target: Option<(&str, IpAddr)>) {
        egui::Frame::new().inner_margin(14.0).show(ui, |ui| {
            if let Some(error) = &self.error {
                ui.add(egui::Label::new(RichText::new(error).color(theme::RED)).wrap());
            } else if target.is_some() {
                ui.add(
                    egui::Label::new(
                        RichText::new("SSH disconnected. Click Connect SSH to reconnect.")
                            .color(theme::MUTED),
                    )
                    .wrap(),
                );
            } else {
                ui.add(
                    egui::Label::new(
                        RichText::new("Select an online Tailscale computer to open a terminal.")
                            .color(theme::MUTED),
                    )
                    .wrap(),
                );
            }
        });
    }
}

impl Session {
    fn start(ctx: &egui::Context, name: &str, ip: IpAddr, zoom: f32) -> anyhow::Result<Self> {
        let ctx = ctx.clone();
        let config = TerminalConfig {
            font_size: FONT_SIZE,
            zoom_factor: zoom,
            idle_poll_interval_ms: 0,
            osc52_write_enabled: false,
            ..TerminalConfig::default()
        };
        let pty = PtyBackend::spawn_with_repaint(
            ssh_config(ip),
            Box::new(move || {
                ctx.request_repaint();
            }),
        )?;
        Ok(Self {
            name: name.to_owned(),
            ip,
            terminal: TerminalRuntime::with_config(pty, config),
            focus: None,
            want_focus: false,
            grid: None,
            error: None,
        })
    }

    /// Whether ssh is still running. A process that can't be checked counts
    /// as gone, so the pane offers to reconnect instead of hanging on it.
    fn running(&mut self) -> bool {
        matches!(self.terminal.input_mut().try_wait(), Ok(None))
    }

    fn note_io_error(&mut self) {
        // Once ssh has exited, writes fail as expected; its exit code says why.
        if let Some(error) = self.terminal.take_io_error()
            && self.running()
        {
            let error = error.to_string();
            if self.error.as_ref() != Some(&error) {
                log::warn!("SSH terminal to {} ({}): {error}", self.name, self.ip);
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
                let status = match self.terminal.input_mut().try_wait() {
                    Ok(Some(code)) => format!("SSH exited ({code}) · Enter to reconnect"),
                    Ok(None) => "SSH".to_owned(),
                    Err(error) => error.to_string(),
                };
                let mut label = format!("{status} · {} · {}", self.name, self.ip);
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
                let mut hover = format!(
                    "{label}\nThe remote shell gets this terminal's size, \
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

fn terminal_ip(node: &Node) -> Option<IpAddr> {
    node.ipv4()
        .into_iter()
        .chain(node.tailscale_ips.iter().copied())
        .find(|&ip| is_tailnet_ip(ip))
}

fn ssh_config(ip: IpAddr) -> PtyConfig {
    let ip = ip.to_string();
    let mut args: Vec<_> = [
        "-tt",
        "-a",
        "-x",
        "-e",
        "none",
        "-oStrictHostKeyChecking=yes",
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
    use super::*;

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
    fn ssh_keeps_the_connection_checked_and_the_host_pinned() {
        let config = ssh_config("100.64.0.1".parse().unwrap());
        assert!(config.args.iter().any(|a| a == "-oServerAliveInterval=15"));
        assert!(
            config
                .args
                .iter()
                .any(|a| a == "-oStrictHostKeyChecking=yes")
        );
        assert_eq!(config.args.last().map(String::as_str), Some("100.64.0.1"));
    }
}
