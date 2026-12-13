//! The Setup dialog, which runs `cl config` and `cl uninstall` and shows what
//! they report, and the password window `sudo` asks through meanwhile.

use std::io::{BufRead, BufReader, Read};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use eframe::egui::{self, RichText};

use super::widgets::{self, Button, Kind};
use super::{Gui, split_log_line, theme};

/// What the dialog last ran.
#[derive(Clone, Copy, PartialEq)]
#[cfg_attr(target_os = "macos", allow(dead_code))]
enum Job {
    Check,
    Fix,
    Uninstall,
}

/// One run of `cl config` or `cl uninstall`.
struct Run {
    job: Job,
    lines: Arc<Mutex<Vec<String>>>,
    /// Whether it succeeded, once it has finished.
    done: Arc<Mutex<Option<bool>>>,
    /// The script `sudo` runs to ask for a password, removed afterwards.
    #[cfg(target_os = "linux")]
    _askpass: Option<tempfile::TempPath>,
}

impl Run {
    fn finished(&self) -> Option<bool> {
        *self.done.lock().unwrap()
    }
}

#[derive(Default)]
pub(super) struct Setup {
    run: Option<Run>,
    confirm_uninstall: bool,
    /// Set by the Uninstall menu item, for `open_setup`.
    ask_uninstall: bool,
    /// Chrome's user data directory, when it isn't the default.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    chrome_dir: String,
}

impl Setup {
    pub(super) fn is_open(&self) -> bool {
        self.run.is_some()
    }
}

/// A line of `cl config` output.
#[derive(Debug, PartialEq)]
enum Line<'a> {
    /// `[ ok ] name   detail`, with its mark.
    Item {
        mark: &'a str,
        name: &'a str,
        detail: &'a str,
    },
    /// An indented line under an item, such as `To fix: …`.
    Note(&'a str),
    Text(&'a str),
}

fn parse(line: &str) -> Line<'_> {
    if let Some(rest) = line.strip_prefix('[')
        && let Some((mark, item)) = rest.split_once("] ")
        && matches!(mark, " ok " | "    " | "warn" | "FAIL")
    {
        let item = item.trim_end();
        // The name is padded to 18 columns, and may contain spaces.
        let (name, detail) = match item.get(..18) {
            Some(name) if item.as_bytes().get(18) == Some(&b' ') => (name, &item[19..]),
            _ => item.split_once("  ").unwrap_or((item, "")),
        };
        return Line::Item {
            mark,
            name: name.trim(),
            detail: detail.trim(),
        };
    }
    if line.starts_with("    ") {
        return Line::Note(line.trim());
    }
    Line::Text(line.trim())
}

/// The password window `sudo` opens through `SUDO_ASKPASS`. Prints the
/// password, or fails when cancelled so `sudo` stops asking.
#[cfg(target_os = "linux")]
pub fn askpass(prompt: &str) -> Result<()> {
    super::check_display()?;
    let answer: Arc<Mutex<Option<String>>> = Arc::default();
    let prompt = match prompt.trim() {
        "" => "Password:".to_owned(),
        p => p.to_owned(),
    };
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Computer Link setup")
            .with_app_id(crate::settings::APP_ID)
            .with_inner_size([420.0, 210.0])
            .with_min_inner_size([320.0, 180.0]),
        persist_window: false,
        ..Default::default()
    };
    let shared = answer.clone();
    eframe::run_native(
        "Computer Link setup",
        options,
        Box::new(move |cc| {
            theme::apply(&cc.egui_ctx);
            Ok(Box::new(Askpass {
                prompt,
                password: String::new(),
                answer: shared,
                focused_once: false,
            }))
        }),
    )
    .map_err(|e| anyhow::anyhow!("could not open the password window: {e}"))?;
    let password = answer.lock().unwrap().take().context("cancelled")?;
    println!("{password}");
    Ok(())
}

#[cfg(target_os = "linux")]
struct Askpass {
    prompt: String,
    password: String,
    answer: Arc<Mutex<Option<String>>>,
    focused_once: bool,
}

#[cfg(target_os = "linux")]
impl eframe::App for Askpass {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(theme::PANEL).inner_margin(18.0))
            .show(ui, |ui| {
                ui.label(
                    RichText::new("Setup needs administrator access").font(theme::semibold(16.0)),
                );
                ui.add(
                    egui::Label::new(
                        RichText::new(
                            "Computer Link is making the system changes you asked for in Setup.",
                        )
                        .small()
                        .color(theme::MUTED),
                    )
                    .wrap(),
                );
                ui.add_space(6.0);
                let prompt_label = ui.add(egui::Label::new(&self.prompt).wrap());
                let edit = ui
                    .add(
                        egui::TextEdit::singleline(&mut self.password)
                            .password(true)
                            .desired_width(f32::INFINITY),
                    )
                    .labelled_by(prompt_label.id);
                if !self.focused_once {
                    edit.request_focus();
                    self.focused_once = true;
                }
                let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                let escape = ui.input(|i| i.key_pressed(egui::Key::Escape));
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    let ok = ui
                        .add(Button::new("Continue").kind(Kind::Primary))
                        .clicked();
                    if ok || enter {
                        *self.answer.lock().unwrap() = Some(std::mem::take(&mut self.password));
                        ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                    if ui.add(Button::new("Cancel").kind(Kind::Ghost)).clicked() || escape {
                        ui.ctx().send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                });
            });
    }
}

/// Writes the script `sudo` runs as its askpass helper: this program's
/// hidden `askpass` command.
#[cfg(target_os = "linux")]
pub(super) fn askpass_script(exe: &std::path::Path) -> Result<tempfile::TempPath> {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    let mut file = tempfile::Builder::new()
        .prefix("computer-link-askpass-")
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempfile()?;
    let quoted = exe.to_string_lossy().replace('\'', r"'\''");
    writeln!(file, "#!/bin/sh\nexec '{quoted}' askpass \"$@\"")?;
    // Closed, so running it doesn't fail as a busy file.
    Ok(file.into_temp_path())
}

impl Gui {
    fn start_setup_job(&mut self, ctx: &egui::Context, job: Job) {
        let args: Vec<String> = match job {
            Job::Check => vec!["config".into(), "--check".into()],
            // Never restarts the background host, which would end the
            // session this window may be controlled through.
            Job::Fix => vec!["config".into(), "--yes".into(), "--keep-host".into()],
            Job::Uninstall => vec!["uninstall".into(), "--yes".into()],
        };
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let args = {
            let mut args = args;
            let dir = self.setup.chrome_dir.trim();
            if !dir.is_empty() {
                args.push(format!("--chrome-user-data-dir={dir}"));
            }
            args
        };
        match spawn(&args, ctx.clone()) {
            Ok(run) => {
                let run = Run { job, ..run };
                self.setup.run = Some(run);
            }
            Err(e) => self.notice = Some(format!("{e:#}")),
        }
    }

    /// Opens the Setup dialog at its uninstall question.
    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    pub(super) fn setup_uninstall(&mut self) {
        self.setup.ask_uninstall = true;
    }

    pub(super) fn open_setup(&mut self, ctx: &egui::Context) {
        self.show_setup = true;
        self.setup.confirm_uninstall = std::mem::take(&mut self.setup.ask_uninstall);
        let running = self
            .setup
            .run
            .as_ref()
            .is_some_and(|r| r.finished().is_none());
        if !running {
            self.start_setup_job(ctx, Job::Check);
        }
    }

    pub(super) fn setup_window(&mut self, ctx: &egui::Context) {
        if !self.show_setup {
            return;
        }
        let running = self
            .setup
            .run
            .as_ref()
            .is_some_and(|r| r.finished().is_none());
        let mut start = None;
        let (close, dismissed) = widgets::dialog(ctx, "setup", 620.0, |ui| {
            let close = widgets::dialog_header(ui, "Setup and diagnostics", true);
            let lead = "What Computer Link needs on this computer. Set up installs this build \
                        and makes the fixes listed below.";
            ui.add(egui::Label::new(RichText::new(lead).small().color(theme::MUTED)).wrap());
            ui.add_space(4.0);
            let height = (ctx.content_rect().height() - 330.0).clamp(140.0, 420.0);
            widgets::inset_surface().inner_margin(10.0).show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .min_scrolled_height(height)
                    .max_height(height)
                    .auto_shrink([false, false])
                    .stick_to_bottom(running)
                    .show(ui, |ui| match &self.setup.run {
                        Some(run) => output(ui, &run.lines.lock().unwrap()),
                        None => {
                            ui.label(
                                RichText::new("Click Check again to run diagnostics.")
                                    .color(theme::MUTED),
                            );
                        }
                    });
            });
            if let Some(run) = &self.setup.run {
                ui.horizontal(|ui| {
                    let (text, color) = match (run.job, run.finished()) {
                        (Job::Check, None) => ("Checking…", theme::AMBER),
                        (Job::Fix, None) => ("Setting up…", theme::AMBER),
                        (Job::Uninstall, None) => ("Uninstalling…", theme::AMBER),
                        (Job::Uninstall, Some(true)) => {
                            ("Computer Link was removed from this account.", theme::GREEN)
                        }
                        (_, Some(true)) => ("Computer Link is ready.", theme::GREEN),
                        (Job::Uninstall, Some(false)) => (
                            "Uninstalling failed. Check the log above for details.",
                            theme::RED,
                        ),
                        (_, Some(false)) => (
                            "Some checks need attention. Click Set up to fix them.",
                            theme::RED,
                        ),
                    };
                    if run.finished().is_none() {
                        ui.add(widgets::Spinner::default());
                    } else {
                        widgets::dot(ui, color);
                    }
                    ui.label(RichText::new(text).color(color));
                });
            }
            ui.add_space(2.0);
            ui.horizontal_wrapped(|ui| {
                let set_up = Button::new("Set up").kind(Kind::Primary);
                let hint = if cfg!(target_os = "linux") {
                    "Installs this build and fixes what is missing. System changes ask for \
                     your password. A running host is left alone."
                } else if cfg!(windows) {
                    "Installs this build and fixes what is missing. System changes ask for \
                     administrator permission. A running host is left alone."
                } else if cfg!(target_os = "macos") {
                    "Installs this build, registers LaunchAgents, connects Tailscale, and fixes \
                     missing Homebrew plugins. A running host is left alone."
                } else {
                    "Fixes what Computer Link can set up by itself."
                };
                if ui
                    .add_enabled(!running, set_up)
                    .on_hover_text(hint)
                    .on_disabled_hover_text("Wait for the current setup task to finish")
                    .clicked()
                {
                    start = Some(Job::Fix);
                }
                if ui
                    .add_enabled(!running, Button::new("Check again"))
                    .on_disabled_hover_text("Wait for the current setup task to finish")
                    .clicked()
                {
                    start = Some(Job::Check);
                }
            });
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            egui::CollapsingHeader::new(
                RichText::new("Chrome companion")
                    .small()
                    .color(theme::MUTED),
            )
            .id_salt("setup_chrome")
            .show(ui, |ui| {
                let chrome_label = ui.add(
                    egui::Label::new(
                        RichText::new(
                            "Chrome's user data folder, when Chrome doesn't use the default one.",
                        )
                        .small()
                        .weak(),
                    )
                    .wrap(),
                );
                ui.add(
                    egui::TextEdit::singleline(&mut self.setup.chrome_dir)
                        .hint_text("Default")
                        .desired_width(f32::INFINITY),
                )
                .labelled_by(chrome_label.id);
            });
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            {
                ui.add_space(4.0);
                widgets::rule(ui);
                ui.add_space(4.0);
                if self.setup.confirm_uninstall {
                    let text = "Stop hosting and remove what setup added for this account: the \
                                installed copy, the terminal command, the startup entry, the \
                                Chrome companion and the coding agent tools. Your preferences \
                                and shared folders are kept.";
                    ui.add(egui::Label::new(RichText::new(text).color(theme::TEXT)).wrap());
                    ui.horizontal(|ui| {
                        let go = Button::new("Uninstall").kind(Kind::Danger);
                        if ui
                            .add_enabled(!running, go)
                            .on_disabled_hover_text("Wait for the current setup task to finish")
                            .clicked()
                        {
                            start = Some(Job::Uninstall);
                            self.setup.confirm_uninstall = false;
                        }
                        if ui.add(Button::new("Cancel").kind(Kind::Ghost)).clicked() {
                            self.setup.confirm_uninstall = false;
                        }
                    });
                } else {
                    let uninstall = Button::new("Uninstall…").kind(Kind::Ghost);
                    if ui
                        .add_enabled(!running, uninstall)
                        .on_hover_text("Remove Computer Link from this account")
                        .on_disabled_hover_text("Wait for the current setup task to finish")
                        .clicked()
                    {
                        self.setup.confirm_uninstall = true;
                    }
                }
            }
            close
        });
        if let Some(job) = start {
            self.start_setup_job(ctx, job);
        }
        // Closing leaves a running job going; reopening shows it.
        if close || dismissed {
            self.show_setup = false;
        }
    }
}

/// Starts `cl <args>` with its output collected line by line.
fn spawn(args: &[String], ctx: egui::Context) -> Result<Run> {
    let exe = std::env::current_exe().context("cannot find the Computer Link program")?;
    let mut command = Command::new(&exe);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(crate::CREATE_NO_WINDOW);
    }
    #[cfg(target_os = "linux")]
    let askpass = {
        // Without a terminal, `sudo` asks through this window. It needs
        // DISPLAY set to try, even where the window opens on Wayland.
        crate::launcher::detach(&mut command);
        let script = askpass_script(&exe)?;
        command.env("SUDO_ASKPASS", &script);
        if std::env::var_os("DISPLAY").is_none() {
            command.env(
                "DISPLAY",
                std::env::var_os("WAYLAND_DISPLAY").unwrap_or_else(|| "wayland-0".into()),
            );
        }
        Some(script)
    };
    let mut child = command.spawn().context("could not start Computer Link")?;
    let lines: Arc<Mutex<Vec<String>>> = Arc::default();
    let done: Arc<Mutex<Option<bool>>> = Arc::default();
    let out: Box<dyn Read + Send> = Box::new(child.stdout.take().unwrap());
    let err: Box<dyn Read + Send> = Box::new(child.stderr.take().unwrap());
    // Results go to stdout, and log lines to stderr.
    let readers: Vec<_> = [(out, false), (err, true)]
        .into_iter()
        .map(|(stream, logged)| {
            let (lines, ctx) = (lines.clone(), ctx.clone());
            std::thread::spawn(move || {
                for line in BufReader::new(stream).lines().map_while(Result::ok) {
                    let line = match split_log_line(&line) {
                        _ if !logged => line,
                        ("ERROR", msg) => format!("Error: {msg}"),
                        (_, msg) => msg.to_owned(),
                    };
                    // The button does what the terminal hint says.
                    let line = line.replace("Run `cl config` to set it up", "Click Set up");
                    lines.lock().unwrap().push(line);
                    ctx.request_repaint();
                }
            })
        })
        .collect();
    {
        let done = done.clone();
        std::thread::spawn(move || {
            for reader in readers {
                let _ = reader.join();
            }
            let ok = child.wait().is_ok_and(|status| status.success());
            *done.lock().unwrap() = Some(ok);
            ctx.request_repaint();
        });
    }
    Ok(Run {
        job: Job::Check,
        lines,
        done,
        #[cfg(target_os = "linux")]
        _askpass: askpass,
    })
}

/// The collected output, with each checked item on a row of its own.
fn output(ui: &mut egui::Ui, lines: &[String]) {
    ui.spacing_mut().item_spacing.y = 3.0;
    for line in lines {
        match parse(line) {
            Line::Item { mark, name, detail } => {
                let (color, tag) = match mark {
                    " ok " => (theme::GREEN, "OK"),
                    "warn" => (theme::AMBER, "Warn"),
                    "FAIL" => (theme::RED, "Fail"),
                    _ => (theme::FAINT, ""),
                };
                ui.horizontal_wrapped(|ui| {
                    widgets::dot(ui, color);
                    if !tag.is_empty() {
                        ui.label(RichText::new(tag).font(theme::mono(11.0)).color(color));
                    }
                    ui.label(RichText::new(name).font(theme::semibold(13.0)));
                    ui.label(RichText::new(detail).color(theme::MUTED));
                });
            }
            Line::Note(text) => {
                let is_fix = text.starts_with("To fix:");
                let color = if is_fix { theme::AMBER } else { theme::MUTED };
                let rich = if is_fix {
                    RichText::new(text).font(theme::mono(11.5)).color(color)
                } else {
                    RichText::new(text).small().color(color)
                };
                ui.horizontal_wrapped(|ui| {
                    ui.add_space(18.0);
                    ui.add(egui::Label::new(rich).wrap());
                });
            }
            Line::Text("") => {}
            Line::Text(text) => {
                let color = if text.starts_with("Error:") {
                    theme::RED
                } else {
                    theme::TEXT
                };
                ui.add(egui::Label::new(RichText::new(text).color(color)).wrap());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_config_output() {
        assert_eq!(
            parse("[ ok ] GStreamer          1.24.2"),
            Line::Item {
                mark: " ok ",
                name: "GStreamer",
                detail: "1.24.2"
            }
        );
        assert_eq!(
            parse("[FAIL] Background host    could not register startup: no"),
            Line::Item {
                mark: "FAIL",
                name: "Background host",
                detail: "could not register startup: no"
            }
        );
        assert_eq!(
            parse("       To fix: sudo ufw allow 47820/udp"),
            Line::Note("To fix: sudo ufw allow 47820/udp")
        );
        assert_eq!(
            parse("Computer Link is ready."),
            Line::Text("Computer Link is ready.")
        );
    }
}
