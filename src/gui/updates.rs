//! "Check for updates" in the launcher header: checks GitHub, builds and
//! installs a newer commit in the background, then restarts the launcher on it.
//!
//! The launcher also checks on its own when it opens and every
//! [`CHECK_EVERY`] after, because it is usually opened without a terminal
//! (autostart, the tray, the Chrome extension), where a plain `cl`'s check
//! doesn't run. An automatic check only fetches: a newer commit shows as
//! the "Update to" button, and building it waits for a click.

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant};

use anyhow::Result;
use eframe::egui::{self, RichText, Ui};

use super::widgets::{Button, Kind};
use super::{Gui, push_log, theme};
use crate::update::{self, Check};

/// How long "Up to date" shows before the button comes back.
const SHOW_RESULT: Duration = Duration::from_secs(10);
/// How often an open launcher looks for a newer commit by itself.
const CHECK_EVERY: Duration = Duration::from_secs(60 * 60);

#[derive(Default)]
pub(super) enum Updates {
    #[default]
    Idle,
    Checking {
        job: Receiver<Result<Check>>,
        /// Started by the launcher, not the button: only a newer commit or
        /// a lasting problem is shown, and other results go to Activity.
        automatic: bool,
    },
    Checked(Check, Instant),
    Building {
        summary: String,
        job: Receiver<Result<PathBuf>>,
    },
    /// Installed, waiting to restart once no session is open.
    Installed(PathBuf),
    Restarting,
}

/// Runs `job` on its own thread and repaints when it finishes.
fn spawn<T: Send + 'static>(
    ctx: &egui::Context,
    job: impl FnOnce() -> T + Send + 'static,
) -> Receiver<T> {
    let (tx, rx) = mpsc::channel();
    let ctx = ctx.clone();
    std::thread::spawn(move || {
        let _ = tx.send(job());
        ctx.request_repaint();
    });
    rx
}

/// The finished result of a background job, if there is one yet.
fn finished<T>(job: &Receiver<Result<T>>) -> Option<Result<T>> {
    match job.try_recv() {
        Ok(result) => Some(result),
        Err(TryRecvError::Empty) => None,
        Err(TryRecvError::Disconnected) => Some(Err(anyhow::anyhow!("the update stopped"))),
    }
}

impl Gui {
    /// Whether the program file was replaced, so new sessions can't start
    /// until the launcher restarts.
    pub(super) fn update_installed(&self) -> bool {
        matches!(self.updates, Updates::Installed(_) | Updates::Restarting)
    }

    /// Starts a check when the launcher opens and every [`CHECK_EVERY`]
    /// after, while nothing else is going on.
    fn check_automatically(&mut self, ctx: &egui::Context) {
        let due = self
            .update_checked
            .is_none_or(|at| at.elapsed() >= CHECK_EVERY);
        if self.launcher.is_none() || !due || !matches!(self.updates, Updates::Idle) {
            return;
        }
        let first = self.update_checked.replace(Instant::now()).is_none();
        // A build that can't update itself never will, so say why once.
        if let Some(why) = update::unavailable() {
            push_log(&self.log, format!("update: {why}"));
            if first {
                self.notice
                    .get_or_insert(format!("ORD can't update itself: {why}"));
            }
            return;
        }
        push_log(&self.log, "update: checking GitHub".into());
        self.updates = Updates::Checking {
            job: spawn(ctx, update::check),
            automatic: true,
        };
    }

    /// Moves the update along. Called every frame.
    pub(super) fn poll_updates(&mut self, ctx: &egui::Context) {
        self.check_automatically(ctx);
        match &self.updates {
            Updates::Checking { job, automatic } => {
                let automatic = *automatic;
                let Some(result) = finished(job) else { return };
                self.updates = match result {
                    Ok(check) if automatic && !matches!(check, Check::Available { .. }) => {
                        let text = match &check {
                            Check::Ahead { ours, tracking } => {
                                format!("this build ({ours}) is newer than {tracking}")
                            }
                            _ => "ORD is up to date".into(),
                        };
                        push_log(&self.log, format!("update: {text}"));
                        Updates::Idle
                    }
                    Err(e) if automatic => {
                        // Usually offline. The next check, or the button, tries again.
                        push_log(&self.log, format!("update: could not check: {e:#}"));
                        Updates::Idle
                    }
                    Ok(check) => {
                        let text = match &check {
                            Check::Current(commit) => format!("ORD is up to date ({commit})"),
                            Check::Ahead { ours, tracking } => {
                                format!("this build ({ours}) is newer than {tracking}")
                            }
                            Check::Available { summary, .. } => {
                                format!("an update is available: {summary}")
                            }
                        };
                        push_log(&self.log, format!("update: {text}"));
                        Updates::Checked(check, Instant::now())
                    }
                    Err(e) => {
                        self.notice = Some(format!("Could not check for updates: {e:#}"));
                        Updates::Idle
                    }
                };
            }
            Updates::Checked(Check::Current(_) | Check::Ahead { .. }, at)
                if at.elapsed() >= SHOW_RESULT =>
            {
                self.updates = Updates::Idle;
            }
            Updates::Building { summary, job } => {
                let Some(result) = finished(job) else { return };
                self.updates = match result {
                    Ok(exe) => {
                        push_log(&self.log, format!("update: installed {summary}"));
                        Updates::Installed(exe)
                    }
                    Err(e) => {
                        self.notice = Some(format!("Could not update: {e:#}"));
                        Updates::Idle
                    }
                };
            }
            _ => {}
        }
        if matches!(self.updates, Updates::Installed(_)) && self.open_sessions() == 0 {
            self.restart_for_update();
        }
    }

    fn open_sessions(&mut self) -> usize {
        self.sessions
            .iter_mut()
            .map(|s| s.proc.running())
            .filter(|&running| running)
            .count()
    }

    fn restart_for_update(&mut self) {
        let Updates::Installed(exe) = &self.updates else {
            return;
        };
        self.updates = match update::restart_launcher(exe) {
            Ok(()) => {
                push_log(&self.log, "update: restarting ORD".into());
                Updates::Restarting
            }
            Err(e) => {
                self.notice = Some(format!(
                    "ORD was updated but could not restart: {e:#}. Close it and run `cl`"
                ));
                Updates::Idle
            }
        };
    }

    /// The header's update button and what it last found.
    pub(super) fn update_control(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        let status = |ui: &mut Ui, text: &str| {
            ui.add(egui::Label::new(RichText::new(text).color(theme::FAINT)).truncate())
        };
        let busy = |ui: &mut Ui, text: &str| {
            ui.add(egui::Spinner::new().size(14.0));
            status(ui, text)
        };
        match &self.updates {
            Updates::Idle => {
                let button = Button::new("Check for updates")
                    .kind(Kind::Ghost)
                    .height(26.0);
                if ui
                    .add(button)
                    .on_hover_text("Look for a newer ORD on GitHub")
                    .clicked()
                {
                    // A new check replaces the last one's error.
                    if self
                        .notice
                        .as_deref()
                        .is_some_and(|n| n.starts_with("Could not"))
                    {
                        self.notice = None;
                    }
                    push_log(&self.log, "update: checking GitHub".into());
                    self.update_checked = Some(Instant::now());
                    self.updates = Updates::Checking {
                        job: spawn(&ctx, update::check),
                        automatic: false,
                    };
                }
            }
            Updates::Checking { .. } => {
                busy(ui, "Checking for updates");
            }
            Updates::Checked(Check::Current(commit), _) => {
                status(ui, "Up to date").on_hover_text(format!("This is {commit}, the newest"));
            }
            Updates::Checked(Check::Ahead { ours, tracking }, _) => {
                status(ui, "Newer than GitHub").on_hover_text(format!(
                    "This build ({ours}) has commits that aren't on {tracking}, so it's kept"
                ));
            }
            Updates::Checked(Check::Available { commit, summary }, _) => {
                let label = format!("Update to {summary}");
                let button = Button::new(&label).kind(Kind::Primary).height(26.0);
                let response = ui.add(button).on_hover_text(
                    "Builds the new version, which can take several minutes, then restarts \
                     ORD. Sessions open from here end when it restarts. Hosting carries on.",
                );
                if response.clicked() {
                    let (commit, summary) = (commit.clone(), summary.clone());
                    let log = self.log.clone();
                    push_log(&log, format!("update: building {summary}"));
                    let job = spawn(&ctx, move || {
                        update::install_from_launcher(&commit, move |line| {
                            push_log(&log, format!("update: {}", line.trim()));
                        })
                    });
                    self.updates = Updates::Building { summary, job };
                }
            }
            Updates::Building { summary, .. } => {
                busy(ui, &format!("Building {summary}")).on_hover_text(
                    "Cargo's progress is under Activity. ORD restarts when the build is done.",
                );
            }
            Updates::Installed(_) => {
                let open = self.open_sessions();
                let button = Button::new("Restart to update")
                    .kind(Kind::Primary)
                    .height(26.0);
                let ending = format!(
                    "The update is installed. Restarting ends {open} open session{}.",
                    if open == 1 { "" } else { "s" }
                );
                if ui.add(button).on_hover_text(ending).clicked() {
                    self.restart_for_update();
                }
            }
            Updates::Restarting => {
                busy(ui, "Restarting");
            }
        }
    }
}
