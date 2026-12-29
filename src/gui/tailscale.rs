//! Configure Tailscale from the launcher through the Tailscale CLI.
//!
//! Reads live status and preferences (`tailscale status --json --peers=false`
//! and `tailscale debug prefs`) and applies changes via `tailscale up`,
//! `tailscale down`, `tailscale login`, and `tailscale set`. Works on Linux,
//! Windows and macOS; on Linux, commands that require root fall back to
//! `sudo -A` using Computer Link's askpass dialog.

use std::time::Duration;

use super::task::{BgTask, PollState};
use anyhow::{Context, Result, bail};
use eframe::egui::{self, RichText};

use super::theme;
use super::widgets::{self, Button, Kind};
use crate::tailnet::{self, Snapshot};

const CLI_TIMEOUT: Duration = Duration::from_secs(15);
const LOGIN_WAIT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq)]
enum Action {
    Refresh,
    ConfigureForComputerLink,
    SetRunning(bool),
    Login,
    SetShieldsUp(bool),
    SetAcceptDns(bool),
    SetAcceptRoutes(bool),
    SetExitNodeAllowLan(bool),
    ClearExitNode,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Step {
    Cli(&'static [&'static str]),
    Login,
}

/// The Tailscale CLI steps needed to make `snapshot` ready for Computer Link.
fn configure_steps(snapshot: &Snapshot) -> Vec<Step> {
    let mut steps = Vec::new();
    if snapshot.shields_up() {
        steps.push(Step::Cli(&["set", "--shields-up=false"]));
    }
    if snapshot.needs_login() {
        steps.push(Step::Login);
    } else if !snapshot.running() {
        steps.push(Step::Cli(&["up"]));
    }
    steps
}

struct JobResult {
    changed: bool,
    outcome: Result<Option<String>>,
    login_url: Option<String>,
    snapshot: Result<Snapshot>,
}

#[derive(Default)]
pub(super) struct Dialog {
    open: bool,
    /// Prevents the click that opened the dialog from immediately dismissing
    /// the modal backdrop on the same frame.
    just_opened: bool,
    snapshot: Option<Snapshot>,
    notice: Option<String>,
    login_url: Option<String>,
    error: Option<String>,
    job: BgTask<JobResult>,
}

impl Dialog {
    pub(super) fn open(&mut self, rt: &tokio::runtime::Handle, ctx: &egui::Context) {
        self.open = true;
        self.just_opened = true;
        self.run(rt, ctx, Action::Refresh);
    }

    pub(super) fn is_open(&self) -> bool {
        self.open
    }

    fn run(&mut self, rt: &tokio::runtime::Handle, ctx: &egui::Context, action: Action) {
        if self.job.is_running() {
            return;
        }
        self.error = None;
        if action != Action::Refresh {
            self.notice = None;
        }
        self.job = BgTask::spawn(rt, ctx, execute(action));
    }

    /// Draws the Tailscale configuration dialog when open. Returns `true` when
    /// a change finished and the launcher should refresh its Tailscale state.
    pub(super) fn show(&mut self, rt: &tokio::runtime::Handle, ctx: &egui::Context) -> bool {
        let mut should_refresh_launcher = false;
        match self.job.poll_state() {
            PollState::Ready(result) => {
                should_refresh_launcher = result.changed;
                match result.outcome {
                    Ok(note) => {
                        self.notice = note;
                        self.error = None;
                    }
                    Err(e) => {
                        self.notice = None;
                        self.error = Some(format!("{e:#}"));
                    }
                }
                if result.login_url.is_some() {
                    self.login_url = result.login_url;
                }
                match result.snapshot {
                    Ok(snapshot) => {
                        if snapshot.running() {
                            self.login_url = None;
                        } else if !snapshot.auth_url.is_empty() {
                            self.login_url = Some(snapshot.auth_url.clone());
                        }
                        self.snapshot = Some(snapshot);
                    }
                    Err(e) => {
                        self.snapshot = None;
                        let msg = format!("{e:#}");
                        if let Some(prev) = &mut self.error {
                            prev.push_str(&format!("\n{msg}"));
                        } else {
                            self.error = Some(msg);
                        }
                    }
                }
            }
            PollState::Pending => {}
            PollState::Closed => {
                self.error =
                    Some("Could not read Tailscale status. Click Refresh to try again.".into());
            }
        }
        if !self.open {
            return should_refresh_launcher;
        }

        let busy = self.job.is_running();
        let mut next: Option<Action> = None;
        let (close, dismissed) = widgets::dialog(ctx, "tailscale_config", 460.0, |ui| {
            let close = widgets::dialog_header(ui, "Tailscale", true);
            ui.add(
                egui::Label::new(
                    RichText::new(
                        "Configure Tailscale on this computer through the Tailscale CLI.",
                    )
                    .small()
                    .color(theme::MUTED),
                )
                .wrap(),
            );
            ui.add_space(6.0);

            if let Some(snapshot) = &self.snapshot {
                let (dot_color, headline) = status_summary(snapshot);
                widgets::inset_surface().inner_margin(10.0).show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        widgets::dot(ui, dot_color);
                        ui.label(RichText::new(headline).font(theme::semibold(13.0)));
                    });
                    if let Some(account) = snapshot.prefs.as_ref().and_then(|p| p.account()) {
                        ui.add(
                            egui::Label::new(
                                RichText::new(format!("Account: {account}"))
                                    .small()
                                    .color(theme::MUTED),
                            )
                            .wrap(),
                        );
                    }
                    let warnings: Vec<&str> = snapshot
                        .health
                        .iter()
                        .map(String::as_str)
                        .filter(|msg| *msg != "Tailscale is stopped.")
                        .collect();
                    for warning in warnings {
                        ui.add(
                            egui::Label::new(RichText::new(warning).small().color(theme::AMBER))
                                .wrap(),
                        );
                    }
                    if snapshot.needs_computer_link_setup() {
                        ui.add_space(4.0);
                        ui.add(
                            egui::Label::new(
                                RichText::new(computer_link_blocker(snapshot))
                                    .small()
                                    .color(theme::AMBER),
                            )
                            .wrap(),
                        );
                        ui.add_space(4.0);
                        let label = if snapshot.needs_login() {
                            "Sign in and configure for Computer Link"
                        } else {
                            "Configure for Computer Link"
                        };
                        if ui
                            .add_enabled(!busy, Button::new(label).kind(Kind::Primary))
                            .on_disabled_hover_text("Talking to Tailscale…")
                            .clicked()
                        {
                            next = Some(Action::ConfigureForComputerLink);
                        }
                    }
                });

                ui.add_space(8.0);

                if snapshot.needs_login() {
                    if ui
                        .add_enabled(
                            !busy,
                            Button::new("Sign in to Tailscale…").kind(Kind::Outline),
                        )
                        .on_disabled_hover_text("Talking to Tailscale…")
                        .clicked()
                    {
                        next = Some(Action::Login);
                    }
                } else {
                    let mut connected = snapshot.running()
                        || snapshot.prefs.as_ref().is_some_and(|p| p.want_running);
                    if ui
                        .add_enabled(!busy, widgets::switch(&mut connected, "Connected"))
                        .on_disabled_hover_text("Talking to Tailscale…")
                        .changed()
                    {
                        next = Some(Action::SetRunning(connected));
                    }
                }

                if let Some(prefs) = &snapshot.prefs {
                    let mut allow_incoming = !prefs.shields_up;
                    if ui
                        .add_enabled(
                            !busy,
                            widgets::switch(&mut allow_incoming, "Allow incoming connections"),
                        )
                        .on_disabled_hover_text("Talking to Tailscale…")
                        .changed()
                    {
                        next = Some(Action::SetShieldsUp(!allow_incoming));
                    }
                    ui.add(
                        egui::Label::new(
                            RichText::new(
                                "Required so other computers can connect to this one (turns off Shields Up).",
                            )
                            .small()
                            .color(theme::MUTED),
                        )
                        .wrap(),
                    );

                    ui.add_space(4.0);
                    let mut accept_dns = prefs.corp_dns;
                    if ui
                        .add_enabled(
                            !busy,
                            widgets::switch(&mut accept_dns, "Use Tailscale DNS (MagicDNS)"),
                        )
                        .on_disabled_hover_text("Talking to Tailscale…")
                        .changed()
                    {
                        next = Some(Action::SetAcceptDns(accept_dns));
                    }
                    ui.add(
                        egui::Label::new(
                            RichText::new(
                                "Turn off if Tailscale DNS interferes with your router DNS or internet.",
                            )
                            .small()
                            .color(theme::MUTED),
                        )
                        .wrap(),
                    );

                    ui.add_space(4.0);
                    let mut accept_routes = prefs.route_all;
                    if ui
                        .add_enabled(
                            !busy,
                            widgets::switch(&mut accept_routes, "Accept subnet routes"),
                        )
                        .on_disabled_hover_text("Talking to Tailscale…")
                        .changed()
                    {
                        next = Some(Action::SetAcceptRoutes(accept_routes));
                    }

                    if let Some(exit_node) = prefs.exit_node() {
                        ui.add_space(6.0);
                        widgets::rule(ui);
                        ui.add_space(4.0);
                        ui.horizontal_wrapped(|ui| {
                            ui.label(RichText::new("Exit node active:").color(theme::AMBER));
                            ui.label(
                                RichText::new(exit_node)
                                    .font(theme::mono(12.0))
                                    .color(theme::AMBER),
                            );
                            if ui
                                .add_enabled(
                                    !busy,
                                    Button::new("Turn off exit node").kind(Kind::Outline),
                                )
                                .on_disabled_hover_text("Talking to Tailscale…")
                                .clicked()
                            {
                                next = Some(Action::ClearExitNode);
                            }
                        });
                        let mut allow_lan = prefs.exit_node_allow_lan_access;
                        if ui
                            .add_enabled(
                                !busy,
                                widgets::switch(
                                    &mut allow_lan,
                                    "Allow local network access with exit node",
                                ),
                            )
                            .on_disabled_hover_text("Talking to Tailscale…")
                            .changed()
                        {
                            next = Some(Action::SetExitNodeAllowLan(allow_lan));
                        }
                    }
                } else {
                    ui.add_space(4.0);
                    ui.add(
                        egui::Label::new(
                            RichText::new(
                                "Tailscale preferences are unavailable while the Tailscale service is not responding.",
                            )
                            .small()
                            .color(theme::MUTED),
                        )
                        .wrap(),
                    );
                }
            } else if !busy && self.error.is_none() {
                ui.add(
                    egui::Label::new(
                        RichText::new("Tailscale status unavailable. Click Refresh to try again.")
                            .color(theme::MUTED),
                    )
                    .wrap(),
                );
            }

            if let Some(url) = &self.login_url {
                ui.add_space(6.0);
                ui.label(
                    RichText::new("Open this link in your browser to finish signing in:")
                        .small()
                        .color(theme::MUTED),
                );
                ui.scope(|ui| {
                    ui.set_max_width(ui.available_width());
                    ui.add(
                        egui::Hyperlink::from_label_and_url(
                            RichText::new(url).font(theme::mono(11.5)),
                            url,
                        )
                        .open_in_new_tab(true),
                    );
                });
            }
            if let Some(notice) = &self.notice {
                ui.add_space(4.0);
                ui.add(egui::Label::new(RichText::new(notice).small().color(theme::GREEN)).wrap());
            }
            if let Some(error) = &self.error {
                ui.add_space(4.0);
                ui.add(egui::Label::new(RichText::new(error).small().color(theme::RED)).wrap());
            }

            ui.add_space(6.0);
            ui.horizontal(|ui| {
                if ui
                    .add_enabled(!busy, Button::new("Refresh"))
                    .on_disabled_hover_text("Talking to Tailscale…")
                    .clicked()
                {
                    next = Some(Action::Refresh);
                }
                if busy {
                    ui.add(widgets::Spinner::default());
                    ui.label(
                        RichText::new("Talking to Tailscale…")
                            .small()
                            .color(theme::MUTED),
                    );
                }
            });
            close
        });

        let just_opened = std::mem::take(&mut self.just_opened);
        self.open = !close && (just_opened || !dismissed);
        if let Some(action) = next {
            self.run(rt, ctx, action);
        }
        should_refresh_launcher
    }
}

fn status_summary(snapshot: &Snapshot) -> (egui::Color32, String) {
    let name = snapshot.self_node.short_name();
    let ip = snapshot
        .self_node
        .ipv4()
        .map(|ip| format!(" ({ip})"))
        .unwrap_or_default();
    if snapshot.running() {
        if snapshot.shields_up() {
            (
                theme::AMBER,
                format!("Connected as {name}{ip} · incoming blocked"),
            )
        } else {
            (theme::GREEN, format!("Connected as {name}{ip}"))
        }
    } else if snapshot.needs_login() {
        (theme::RED, "Sign in required".to_owned())
    } else if snapshot.backend_state == "Stopped" {
        (theme::RED, "Disconnected (Tailscale is stopped)".to_owned())
    } else if snapshot.backend_state.is_empty() {
        (theme::AMBER, "Unknown Tailscale state".to_owned())
    } else {
        (
            theme::AMBER,
            format!("Tailscale state: {}", snapshot.backend_state),
        )
    }
}

fn computer_link_blocker(snapshot: &Snapshot) -> String {
    match (!snapshot.running(), snapshot.shields_up()) {
        (true, true) => {
            "Tailscale is disconnected and Shields Up is blocking incoming connections. \
                         Computer Link needs Tailscale connected with incoming connections allowed."
                .to_owned()
        }
        (true, false) if snapshot.needs_login() => {
            "Sign in to Tailscale so Computer Link can reach your other devices.".to_owned()
        }
        (true, false) => {
            "Tailscale is disconnected. Connect it so Computer Link can reach your other devices."
                .to_owned()
        }
        (false, true) => {
            "Shields Up is blocking incoming Tailscale connections, so other computers \
                          cannot connect to this one."
                .to_owned()
        }
        (false, false) => String::new(),
    }
}

#[derive(clap::Subcommand)]
pub(crate) enum Cli {
    Status,
    Configure,
    Login,
    Logout,
    Running {
        #[arg(action=clap::ArgAction::Set)]
        enabled: bool,
    },
    ShieldsUp {
        #[arg(action=clap::ArgAction::Set)]
        enabled: bool,
    },
    AcceptDns {
        #[arg(action=clap::ArgAction::Set)]
        enabled: bool,
    },
    AcceptRoutes {
        #[arg(action=clap::ArgAction::Set)]
        enabled: bool,
    },
    ExitNodeAllowLan {
        #[arg(action=clap::ArgAction::Set)]
        enabled: bool,
    },
    ClearExitNode,
}

impl Cli {
    pub(crate) async fn run(self) -> Result<serde_json::Value> {
        let result = execute(match self {
            Self::Status => Action::Refresh,
            Self::Configure => Action::ConfigureForComputerLink,
            Self::Login => Action::Login,
            Self::Logout => {
                run_write(&["logout"]).await?;
                Action::Refresh
            }
            Self::Running { enabled } => Action::SetRunning(enabled),
            Self::ShieldsUp { enabled } => Action::SetShieldsUp(enabled),
            Self::AcceptDns { enabled } => Action::SetAcceptDns(enabled),
            Self::AcceptRoutes { enabled } => Action::SetAcceptRoutes(enabled),
            Self::ExitNodeAllowLan { enabled } => Action::SetExitNodeAllowLan(enabled),
            Self::ClearExitNode => Action::ClearExitNode,
        })
        .await;
        let note = result.outcome?;
        let state = result.snapshot?;
        let prefs = state.prefs.as_ref();
        Ok(serde_json::json!({
            "state": state.backend_state,
            "health": state.health,
            "shields_up": state.shields_up(),
            "accept_dns": prefs.map(|p|p.corp_dns),
            "accept_routes": prefs.map(|p|p.route_all),
            "exit_node": prefs.and_then(|p|p.exit_node()),
            "exit_node_allow_lan": prefs.map(|p|p.exit_node_allow_lan_access),
            "note": note,
            "login_url": result.login_url
        }))
    }
}

async fn execute(action: Action) -> JobResult {
    let mut login_url = None;
    let (changed, outcome) = match action {
        Action::Refresh => (false, Ok(None)),
        Action::ConfigureForComputerLink => match tailnet::snapshot().await {
            Ok(before) => {
                let steps = configure_steps(&before);
                let mut err = None;
                for step in steps {
                    match step {
                        Step::Cli(args) => {
                            if let Err(e) = run_write(args).await {
                                err = Some(e);
                                break;
                            }
                        }
                        Step::Login => match start_login().await {
                            Ok(url) => login_url = url,
                            Err(e) => {
                                err = Some(e);
                                break;
                            }
                        },
                    }
                }
                // If prefs were unreadable before `up`, double-check `shields_up` now.
                if err.is_none()
                    && before.prefs.is_none()
                    && tailnet::prefs().await.is_ok_and(|p| p.shields_up)
                    && let Err(e) = run_write(&["set", "--shields-up=false"]).await
                {
                    err = Some(e);
                }
                match err {
                    Some(e) => (true, Err(e)),
                    None if login_url.is_some() => (
                        true,
                        Ok(Some(
                            "Opened Tailscale sign-in. Click Refresh after signing in.".into(),
                        )),
                    ),
                    None => (
                        true,
                        Ok(Some("Tailscale is configured for Computer Link.".into())),
                    ),
                }
            }
            Err(e) => (false, Err(e)),
        },
        Action::SetRunning(true) => (
            true,
            run_write(&["up"])
                .await
                .map(|_| Some("Connected Tailscale.".into())),
        ),
        Action::SetRunning(false) => (
            true,
            run_write(&["down"])
                .await
                .map(|_| Some("Disconnected Tailscale.".into())),
        ),
        Action::Login => match start_login().await {
            Ok(url) => {
                login_url = url;
                (
                    true,
                    Ok(Some(
                        "Started Tailscale sign-in. Click Refresh once signed in.".into(),
                    )),
                )
            }
            Err(e) => (true, Err(e)),
        },
        Action::SetShieldsUp(on) => {
            let flag = if on {
                "--shields-up=true"
            } else {
                "--shields-up=false"
            };
            (true, run_write(&["set", flag]).await.map(|_| None))
        }
        Action::SetAcceptDns(on) => {
            let flag = if on {
                "--accept-dns=true"
            } else {
                "--accept-dns=false"
            };
            (true, run_write(&["set", flag]).await.map(|_| None))
        }
        Action::SetAcceptRoutes(on) => {
            let flag = if on {
                "--accept-routes=true"
            } else {
                "--accept-routes=false"
            };
            (true, run_write(&["set", flag]).await.map(|_| None))
        }
        Action::SetExitNodeAllowLan(on) => {
            let flag = if on {
                "--exit-node-allow-lan-access=true"
            } else {
                "--exit-node-allow-lan-access=false"
            };
            (true, run_write(&["set", flag]).await.map(|_| None))
        }
        Action::ClearExitNode => (
            true,
            run_write(&["set", "--exit-node="])
                .await
                .map(|_| Some("Turned off the exit node.".into())),
        ),
    };

    let snapshot = tailnet::snapshot().await;
    JobResult {
        changed,
        outcome,
        login_url,
        snapshot,
    }
}

/// Runs a Tailscale CLI configuration command. On Linux, falls back to
/// `sudo -A` with Computer Link's askpass dialog when `tailscaled` requires
/// root or operator permission.
async fn run_write(args: &[&str]) -> Result<Vec<u8>> {
    match tailnet::run_cli(args, CLI_TIMEOUT).await {
        Ok(out) => Ok(out),
        #[cfg(target_os = "linux")]
        Err(e) if tailnet::needs_elevation(&format!("{e:#}")) => run_with_sudo(args).await,
        Err(e) => Err(e),
    }
}

/// Starts `tailscale login`, waiting briefly for it to either finish or print
/// a browser login URL.
async fn start_login() -> Result<Option<String>> {
    match run_login_direct().await {
        Ok(url) => Ok(url),
        #[cfg(target_os = "linux")]
        Err(e) if tailnet::needs_elevation(&format!("{e:#}")) => run_login_with_sudo().await,
        Err(e) => Err(e),
    }
}

async fn run_login_direct() -> Result<Option<String>> {
    let mut command = tokio::process::Command::new(tailnet::tailscale_bin());
    #[cfg(windows)]
    command.creation_flags(crate::CREATE_NO_WINDOW);
    #[cfg(target_os = "macos")]
    command.env("TAILSCALE_BE_CLI", "1");
    command.arg("login");
    collect_login_url(command, LOGIN_WAIT).await
}

async fn collect_login_url(
    mut command: tokio::process::Command,
    wait: Duration,
) -> Result<Option<String>> {
    use tokio::io::AsyncReadExt;

    #[cfg(target_os = "macos")]
    let guard = tailnet::lock_cli().await;
    let mut child = command
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .context("could not start `tailscale login`")?;
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let outcome = {
        let read_all = async {
            let mut out = Vec::new();
            let mut err = Vec::new();
            let read_out = async {
                if let Some(s) = stdout.as_mut() {
                    let _ = s.read_to_end(&mut out).await;
                }
            };
            let read_err = async {
                if let Some(s) = stderr.as_mut() {
                    let _ = s.read_to_end(&mut err).await;
                }
            };
            let status = child.wait();
            let (_, _, status) = tokio::join!(read_out, read_err, status);
            (status, out, err)
        };
        tokio::time::timeout(wait, read_all).await
    };
    match outcome {
        Ok((Ok(status), out, err)) => {
            #[cfg(target_os = "macos")]
            drop(guard);
            let combined = format!(
                "{}\n{}",
                String::from_utf8_lossy(&out),
                String::from_utf8_lossy(&err)
            );
            if let Some(url) = tailnet::extract_url(&combined) {
                return Ok(Some(url));
            }
            if !status.success() {
                bail!("tailscale login: {}", combined.trim());
            }
            Ok(None)
        }
        Ok((Err(e), _, _)) => Err(e.into()),
        Err(_) => {
            // Reap `tailscale login` before releasing the macOS CLI lock so the
            // follow-up `snapshot()` does not collide on NEVPN IPC.
            let _ = child.kill().await;
            let _ = child.wait().await;
            #[cfg(target_os = "macos")]
            drop(guard);
            // `tailscale login` waits until the browser flow finishes; check
            // whether `tailscaled` already published an AuthURL.
            let url = tailnet::snapshot()
                .await
                .ok()
                .map(|s| s.auth_url)
                .filter(|u| !u.is_empty());
            Ok(url)
        }
    }
}

#[cfg(target_os = "linux")]
async fn run_with_sudo(args: &[&str]) -> Result<Vec<u8>> {
    let exe = std::env::current_exe().context("cannot find the Computer Link program")?;
    let script = super::setup::askpass_script(&exe)?;
    let bin = tailnet::tailscale_bin();
    let mut command = tokio::process::Command::new("sudo");
    command
        .arg("-A")
        .arg(&bin)
        .args(args)
        .env("SUDO_ASKPASS", &script)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    ensure_askpass_display(&mut command);
    let out = tokio::time::timeout(Duration::from_secs(60), command.output())
        .await
        .context("timed out waiting for administrator permission")?
        .context("could not run sudo")?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let stdout = String::from_utf8_lossy(&out.stdout);
        let detail = if !stderr.trim().is_empty() {
            stderr.trim()
        } else {
            stdout.trim()
        };
        bail!("sudo tailscale {}: {detail}", args.join(" "));
    }
    Ok(out.stdout)
}

#[cfg(target_os = "linux")]
async fn run_login_with_sudo() -> Result<Option<String>> {
    let exe = std::env::current_exe().context("cannot find the Computer Link program")?;
    let script = super::setup::askpass_script(&exe)?;
    let bin = tailnet::tailscale_bin();
    let mut command = tokio::process::Command::new("sudo");
    command
        .arg("-A")
        .arg(&bin)
        .arg("login")
        .env("SUDO_ASKPASS", &script);
    ensure_askpass_display(&mut command);
    let result = collect_login_url(command, Duration::from_secs(60)).await;
    drop(script);
    result
}

#[cfg(target_os = "linux")]
fn ensure_askpass_display(command: &mut tokio::process::Command) {
    if std::env::var_os("DISPLAY").is_none() {
        command.env(
            "DISPLAY",
            std::env::var_os("WAYLAND_DISPLAY").unwrap_or_else(|| "wayland-0".into()),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tailnet::{Node, Prefs};

    fn snapshot(state: &str, shields_up: bool) -> Snapshot {
        Snapshot {
            backend_state: state.into(),
            self_node: Node {
                host_name: "macbook".into(),
                ..Default::default()
            },
            auth_url: String::new(),
            health: Vec::new(),
            prefs: Some(Prefs {
                want_running: state == "Running",
                shields_up,
                ..Default::default()
            }),
        }
    }

    #[test]
    fn configure_steps_disable_shields_up_and_bring_tailscale_up() {
        assert_eq!(
            configure_steps(&snapshot("Stopped", true)),
            vec![
                Step::Cli(&["set", "--shields-up=false"]),
                Step::Cli(&["up"])
            ]
        );
        assert_eq!(
            configure_steps(&snapshot("Stopped", false)),
            vec![Step::Cli(&["up"])]
        );
        assert_eq!(
            configure_steps(&snapshot("Running", true)),
            vec![Step::Cli(&["set", "--shields-up=false"])]
        );
        assert_eq!(
            configure_steps(&snapshot("NeedsLogin", true)),
            vec![Step::Cli(&["set", "--shields-up=false"]), Step::Login]
        );
        assert!(configure_steps(&snapshot("Running", false)).is_empty());
    }

    #[test]
    fn dialog_renders_shields_up_blocker_and_configure_button() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let ctx = egui::Context::default();
        let mut dialog = Dialog {
            open: true,
            snapshot: Some(snapshot("Stopped", true)),
            ..Default::default()
        };
        let mut render = || {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(800.0, 600.0),
                    )),
                    ..Default::default()
                },
                |ui| {
                    dialog.show(rt.handle(), ui.ctx());
                },
            );
            output.textures_delta.clear();
            output
        };
        render();
        let output = render();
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
                .any(|t| t.contains("Configure for Computer Link")),
            "rendered texts: {texts:?}"
        );
        assert!(
            texts
                .iter()
                .any(|t| t.contains("Allow incoming connections")),
            "rendered texts: {texts:?}"
        );
        assert!(
            texts.iter().any(|t| t.contains("Use Tailscale DNS")),
            "rendered texts: {texts:?}"
        );
    }
}
