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
    user: String,
    error: Option<String>,
    session: Option<Session>,
}

struct Session {
    // Keep the destination visible even if the launcher selects another device.
    title: String,
    terminal: TerminalRuntime<PtyBackend>,
    focus: Option<egui::Id>,
}

impl Pane {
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
        let height = ui.available_height();
        let running = self.running();
        widgets::card(ui, Some(height), |ui| {
            let mut reset = false;
            widgets::card_header(
                ui,
                Some(Icon::Terminal),
                "Terminal",
                |ui| {
                    if running {
                        reset = ui
                            .add(Button::new("Disconnect").kind(Kind::Danger).height(26.0))
                            .clicked();
                    } else {
                        if ui
                            .add(Button::icon_only(Icon::Close, "Close terminal").height(26.0))
                            .clicked()
                        {
                            self.open = false;
                            reset = true;
                        }
                        if self.session.is_some() {
                            reset |= ui.add(Button::new("New session").height(26.0)).clicked();
                        }
                    }
                },
                |_| {},
            );
            if reset {
                self.session = None;
                self.error = None;
            }
            if let Some(session) = &mut self.session {
                session.show(ui);
            } else if self.open {
                self.setup(ui, node);
            }
        });
    }

    fn setup(&mut self, ui: &mut Ui, node: Option<&Node>) {
        let target = node
            .filter(|node| node.online)
            .and_then(|node| terminal_ip(node).map(|ip| (node.short_name(), ip)));
        egui::ScrollArea::vertical().show(ui, |ui| {
            egui::Frame::new().inner_margin(14.0).show(ui, |ui| {
                ui.spacing_mut().item_spacing.y = 8.0;
                let Some((name, ip)) = target else {
                    ui.weak("Select an online Tailscale computer to open an SSH terminal.");
                    return;
                };
                ui.label(RichText::new(name).font(theme::semibold(15.0)));
                ui.label(RichText::new(ip.to_string()).font(theme::mono(12.0)).weak());
                ui.add_space(4.0);
                ui.label("SSH username");
                ui.add(
                    egui::TextEdit::singleline(&mut self.user)
                        .hint_text("Use SSH default")
                        .desired_width(220.0),
                );
                if ui
                    .add(Button::new("Open SSH terminal").kind(Kind::Primary))
                    .clicked()
                {
                    match Session::start(ui.ctx(), name, ip, self.user.trim()) {
                        Ok(session) => {
                            self.session = Some(session);
                            self.error = None;
                            ui.ctx().request_repaint();
                        }
                        Err(error) => self.error = Some(format!("Could not start SSH. {error:#}")),
                    }
                }
                if let Some(error) = &self.error {
                    ui.colored_label(theme::RED, error);
                } else {
                    ui.weak("The remote computer needs an SSH server and a trusted host key.");
                }
            });
        });
    }
}

impl Session {
    fn start(ctx: &egui::Context, name: &str, ip: IpAddr, user: &str) -> anyhow::Result<Self> {
        anyhow::ensure!(
            user.bytes()
                .all(|c| c.is_ascii_alphanumeric() || b"._@-".contains(&c)),
            "Use letters, numbers, periods, underscores, @ or hyphens for the username."
        );
        let ctx = ctx.clone();
        let config = TerminalConfig {
            font_size: 13.0,
            idle_poll_interval_ms: 0,
            osc52_write_enabled: false,
            ..TerminalConfig::default()
        };
        let pty = PtyBackend::spawn_with_repaint(
            ssh_config(ip, user),
            Box::new(move || {
                ctx.request_repaint();
            }),
        )?;
        Ok(Self {
            title: format!("{name} · {ip}"),
            terminal: TerminalRuntime::with_config(pty, config),
            focus: None,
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
                let response = self.terminal.show(ui).response;
                if self.focus.is_none() {
                    response.request_focus();
                }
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

fn ssh_config(ip: IpAddr, user: &str) -> PtyConfig {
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
    if !user.is_empty() {
        args.extend(["-l".to_owned(), user.to_owned()]);
    }
    args.extend(["--".to_owned(), ip]);
    PtyConfig {
        shell: Some("ssh".into()),
        args,
        env: vec![("SSH_ASKPASS_REQUIRE".into(), "never".into())],
        initial_size: TerminalSize::new(48, 24),
        ..PtyConfig::default()
    }
}
