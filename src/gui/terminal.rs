//! The launcher's interactive OpenSSH terminal.

use std::net::IpAddr;

use eframe::egui::{self, Margin, RichText, Ui};
use egui_xterm::pty::{PtyBackend, PtyConfig};
use egui_xterm::{TerminalConfig, TerminalRuntime, TerminalSize};

use super::theme;
use super::widgets::{self, Button, Icon, Kind};
use crate::tailnet::{Node, is_tailnet_ip};

#[derive(Default)]
pub(super) struct Pane {
    pub(super) open: bool,
    selected_ip: Option<IpAddr>,
    error: Option<String>,
    session: Option<Session>,
}

struct Session {
    // Keep the destination visible even if the launcher selects another device.
    title: String,
    terminal: TerminalRuntime<PtyBackend>,
    focus: Option<egui::Id>,
    size: egui::Vec2,
}

impl Pane {
    pub(super) fn new(open: bool) -> Self {
        Self {
            open,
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

    pub(super) fn poll_hidden(&mut self, ui: &mut Ui) {
        if !self.open
            && let Some(session) = &mut self.session
        {
            // Keep draining the PTY at its last visible size, even while hidden.
            let rect = egui::Rect::from_min_size(ui.cursor().min, session.size);
            let mut hidden = ui.new_child(
                egui::UiBuilder::new()
                    .id_salt("hidden_terminal")
                    .max_rect(rect)
                    .invisible(),
            );
            session.terminal.show(&mut hidden);
        }
    }

    pub(super) fn running(&mut self) -> bool {
        self.session
            .as_mut()
            .is_some_and(|s| !matches!(s.terminal.input_mut().try_wait(), Ok(Some(_))))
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
            running = self.session.is_some();
        }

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
                    if running {
                        if ui
                            .add(Button::new("Disconnect").kind(Kind::Danger).height(26.0))
                            .clicked()
                        {
                            self.session = None;
                        }
                    } else if let Some((name, ip)) = target
                        && ui.add(Button::new("Connect SSH").height(26.0)).clicked()
                    {
                        self.connect(ui.ctx(), name, ip);
                    }
                },
                |_| {},
            );
            if self.open {
                if let Some(session) = &mut self.session {
                    session.show(ui);
                } else {
                    self.status(ui, target);
                }
            }
        });
    }

    fn connect(&mut self, ctx: &egui::Context, name: &str, ip: IpAddr) {
        self.error = None;
        self.session = match Session::start(ctx, name, ip) {
            Ok(session) => Some(session),
            Err(error) => {
                self.error = Some(format!("Could not start SSH to {name}. {error:#}"));
                None
            }
        };
        ctx.request_repaint();
    }

    fn status(&self, ui: &mut Ui, target: Option<(&str, IpAddr)>) {
        egui::Frame::new().inner_margin(14.0).show(ui, |ui| {
            if let Some(error) = &self.error {
                ui.colored_label(theme::RED, error);
            } else if target.is_some() {
                ui.weak("SSH disconnected.");
            } else {
                ui.weak("Select an online Tailscale computer to open a terminal.");
            }
        });
    }
}

impl Session {
    fn start(ctx: &egui::Context, name: &str, ip: IpAddr) -> anyhow::Result<Self> {
        let ctx = ctx.clone();
        let config = TerminalConfig {
            font_size: 13.0,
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
            title: format!("{name} · {ip}"),
            terminal: TerminalRuntime::with_config(pty, config),
            focus: None,
            size: egui::vec2(320.0, 400.0),
        })
    }

    fn show(&mut self, ui: &mut Ui) {
        egui::Frame::new()
            .inner_margin(Margin::symmetric(14, 7))
            .show(ui, |ui| {
                let status = match self.terminal.input_mut().try_wait() {
                    Ok(Some(code)) => format!("SSH exited ({code})"),
                    Ok(None) => "SSH".to_owned(),
                    Err(error) => error.to_string(),
                };
                let label = format!("{status} · {}", self.title);
                ui.add(egui::Label::new(RichText::new(&label).weak()).truncate())
                    .on_hover_text(label);
            });
        egui::Frame::new()
            .inner_margin(6.0)
            .fill(theme::BG)
            .show(ui, |ui| {
                self.size = ui.available_size();
                let response = self.terminal.show(ui).response;
                self.focus = Some(response.id);
            });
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
        initial_size: TerminalSize::new(48, 24),
        ..PtyConfig::default()
    }
}
