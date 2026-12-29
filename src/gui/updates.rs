//! "Check for updates" (the arrow-into-tray icon) in the launcher header: checks GitHub, builds and
//! installs a newer commit in the background, then restarts the launcher on it.
//!
//! When automatic updates are enabled, the launcher keeps itself current without a click, because it is
//! usually opened without a terminal (autostart or the tray), where a plain `cl`'s check doesn't run:
//!
//! - It fetches when it opens, every [`CHECK_EVERY`] after, and as soon as
//!   the source checkout's copy of the remote branch moves (a push or pull
//!   there).
//! - A newer commit builds by itself as soon as it is known, at low priority.
//!   The button builds it straight away. A commit that failed before waits
//!   for a click.
//! - Installing runs `cl config` from the new program ([`update::reconfigure`]).
//! - When its program file is replaced, by this or by `cl update` or
//!   `cl config`, it restarts onto the new one once its sessions finish.
//!   The managed host waits for its connections to finish as well.

use std::collections::HashSet;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant, SystemTime};

use anyhow::Result;
use eframe::egui::{self, RichText, Ui};

use super::task::{BgTask, PollState};
use super::widgets::{self, Button, Icon, Kind};
use super::{AppState, Gui, push_log, theme};
use crate::client::UpdateOutcome;
use crate::update::{self, Check, LauncherInstall};

/// Header label while a newer commit is known.
fn update_available_label(summary: &str) -> String {
    format!("Update to {summary}")
}

/// How long "Up to date" shows before the button comes back.
const SHOW_RESULT: Duration = Duration::from_secs(10);
/// How often an open launcher fetches to look for a newer commit.
/// Matches the background host's upstream fetch interval.
const CHECK_EVERY: Duration = Duration::from_secs(10 * 60);
/// How often it looks at its program file and the checkout's remote branch,
/// which costs only a few file reads.
const LOOK_EVERY: Duration = Duration::from_secs(15);

pub(super) struct RemoteUpdate {
    pub addr: SocketAddr,
    name: String,
    reply: BgTask<Result<UpdateOutcome>>,
}

/// What the launcher watches to update by itself.
#[derive(Default)]
pub(super) struct Watch {
    /// When updates were last checked, by the launcher or the button.
    checked: Option<Instant>,
    /// When the files below were last looked at.
    looked: Option<Instant>,
    /// The checkout's remote branch, from [`update::remote_stamp`].
    remote: Option<Vec<Option<SystemTime>>>,
    /// This launcher's program file, read when the launcher first looks.
    program: Option<update::Program>,
    /// Commits other hosts reported that differ from this build and already
    /// led to a check, so each one checks once instead of on every look.
    compared: HashSet<String>,
    /// The latest full upstream commit seen from `update::check`.
    upstream: Option<String>,
    /// Tailscale peer IDs already sent an automatic update request for
    /// `upstream` (used when background hosting is not running).
    propagated: HashSet<String>,
    /// Last postponed reason logged/shown for a background build, to avoid
    /// repeating the same Activity line on every `LOOK_EVERY` tick.
    postponed_reason: Option<String>,
    /// Cached postponed state from `update.json`, refreshed every `LOOK_EVERY`.
    postponed_state: Option<update::HealthPostponed>,
    /// Whether stale Windows `.old` copies still need cleanup after restart.
    prune_old_pending: Option<bool>,
}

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
    Failed {
        title: &'static str,
        details: String,
        show_details: bool,
    },
    Building {
        commit: String,
        summary: String,
        job: Receiver<Result<LauncherInstall>>,
    },
    /// Installed, waiting to restart once no session is open.
    Installed {
        exe: PathBuf,
        restart_attempted: bool,
    },
    Restarting {
        exe: PathBuf,
        job: Receiver<Result<()>>,
    },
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
    pub(super) fn start_remote_update(
        &mut self,
        addr: SocketAddr,
        name: &str,
        ctx: &egui::Context,
    ) {
        let reply = BgTask::spawn(self.rt.handle(), ctx, crate::client::request_update(addr));
        self.remote_updates.push(RemoteUpdate {
            addr,
            name: name.to_owned(),
            reply,
        });
        push_log(&self.log, format!("Updating Computer Link on {name}…"));
    }

    pub(super) fn poll_remote_updates(&mut self) {
        self.remote_updates.retain_mut(|update| {
            let name = &update.name;
            let message = match update.reply.poll_state() {
                PollState::Pending => return true,
                PollState::Closed => format!("{name}: update request ended unexpectedly"),
                PollState::Ready(Err(e)) => format!("{name}: {e:#}"),
                PollState::Ready(Ok(UpdateOutcome::Current)) => {
                    format!("{name}: Computer Link is up to date")
                }
                PollState::Ready(Ok(UpdateOutcome::RestartPending)) => {
                    format!(
                        "{name}: an update is already installed and waiting for the host to restart"
                    )
                }
                PollState::Ready(Ok(UpdateOutcome::Installed(commit))) => {
                    format!("{name}: installed Computer Link {}", update::short(&commit))
                }
            };
            push_log(&self.log, message);
            false
        });
    }

    /// Whether the program file was replaced, so new sessions can't start
    /// until the launcher restarts.
    pub(super) fn update_installed(&self) -> bool {
        matches!(
            self.updates,
            Updates::Installed { .. } | Updates::Restarting { .. }
        )
    }

    /// Periodic wake cadence needed by `Gui::logic()` when the window is
    /// minimized, occluded, screen-locked, or in App Nap. Returns `None` when
    /// idle and a background host already handles scheduled checks (binary
    /// replacement still wakes `logic()` via `SignalWatcher`).
    pub(super) fn update_logic_wake(&mut self) -> Option<Duration> {
        if matches!(
            self.updates,
            Updates::Installed {
                restart_attempted: false,
                ..
            }
        ) {
            return Some(LOOK_EVERY);
        }
        if self.settings.auto_update {
            if matches!(self.updates, Updates::Checked(Check::Available { .. }, _)) {
                return Some(LOOK_EVERY);
            }
            if !self.is_hosting() {
                return Some(Duration::from_secs(60));
            }
        }
        None
    }

    /// Whether a plain `cl` may restart this launcher without asking:
    /// nothing it runs would end, meaning no session, backup or update build.
    /// One already restarting for an update agrees too.
    pub(super) fn idle_for_restart(&mut self) -> bool {
        #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
        if self.is_hosting() {
            return false;
        }
        self.open_sessions() == 0
            && self.backups.running().is_none()
            && !self.folder_sync.is_running()
            && self.remote_updates.is_empty()
            && !matches!(self.updates, Updates::Building { .. })
    }

    /// Starts checks, builds and restarts by itself: see the module notes.
    /// Looks at most every [`LOOK_EVERY`].
    fn watch_updates(&mut self, ctx: &egui::Context) {
        if self.launcher.is_none()
            || self
                .update_watch
                .looked
                .is_some_and(|at| at.elapsed() < LOOK_EVERY)
        {
            return;
        }
        self.update_watch.looked = Some(Instant::now());
        if self.update_watch.prune_old_pending != Some(false) {
            self.update_watch.prune_old_pending = Some(update::prune_old_copies());
        }
        if self.update_watch.program.is_none() {
            self.update_watch.program = update::Program::running().ok();
        }

        // Something installed a new program over this one: restart onto it.
        let checking = matches!(self.updates, Updates::Idle | Updates::Checked(..));
        if (checking || matches!(self.updates, Updates::Failed { .. }))
            && let Some(program) = &self.update_watch.program
            && program.replaced()
            && !update::in_progress()
        {
            push_log(
                &self.log,
                "update: a new version of Computer Link was installed".into(),
            );
            self.updates = Updates::Installed {
                exe: program.path().to_path_buf(),
                restart_attempted: false,
            };
            return;
        }

        if !self.settings.auto_update || update::streaming() {
            return;
        }
        self.update_watch.postponed_state = update::postponed();

        // A newer commit found earlier builds as soon as it is known, unless
        // commits still landing, battery, low RAM, memory pressure, another
        // cargo build, or the shared heavy-job lock asks it to wait.
        if let Updates::Checked(Check::Available { commit, summary }, _) = &self.updates
            && !update::failed_before(commit)
        {
            if let Some(why) = update::background_build_wait(commit) {
                update::record_postponed(commit, &why);
                self.update_watch.postponed_state = update::postponed();
                if self.update_watch.postponed_reason.as_deref() != Some(why.as_str()) {
                    push_log(&self.log, format!("update: postponed {summary} ({why})"));
                    self.update_watch.postponed_reason = Some(why);
                }
                return;
            }
            self.update_watch.postponed_reason = None;
            let (commit, summary) = (commit.clone(), summary.clone());
            self.build_update(ctx, commit, summary, false);
            return;
        }

        // When background hosting is off (e.g. macOS or client-only setups),
        // propagate the latest upstream commit to other online devices here.
        if !self.is_hosting()
            && !matches!(
                self.updates,
                Updates::Checked(Check::Available { .. }, _)
                    | Updates::Building { .. }
                    | Updates::Installed { .. }
                    | Updates::Restarting { .. }
            )
        {
            self.propagate_peer_updates(ctx);
        }

        // Fetch on schedule. A build starts as soon as a newer commit is known.
        let remote = update::remote_stamp();
        let moved = self.update_watch.remote.is_some() && remote != self.update_watch.remote;
        self.update_watch.remote = remote;
        // Another computer runs a different commit: one of the two is behind,
        // so look now instead of at the next scheduled check.
        let deviation = self.new_deviation();
        let due = moved
            || deviation.is_some()
            || self
                .update_watch
                .checked
                .is_none_or(|at| at.elapsed() >= CHECK_EVERY);
        // Keep a found update on screen while busy; only re-fetch early when
        // the remote moved or another device disagrees.
        if matches!(self.updates, Updates::Checked(Check::Available { .. }, _))
            && !moved
            && deviation.is_none()
        {
            return;
        }
        if !due || !checking {
            return;
        }
        if let Some((device, commit)) = &deviation {
            self.update_watch.compared.insert(commit.clone());
            push_log(
                &self.log,
                format!(
                    "update: {device} runs {} and this computer runs {}, checking GitHub",
                    update::short(commit),
                    update::commit().map_or("an unknown commit", update::short),
                ),
            );
        }
        self.update_watch.checked = Some(Instant::now());
        // A build that can't update itself never will, so log why without
        // flashing a developer-facing error banner on first launch.
        if let Some(why) = update::unavailable() {
            push_log(&self.log, format!("update: {why}"));
            return;
        }
        // Routine scheduled checks stay quiet until they find something to do.
        // Peer-commit deviations already logged above; branch moves still say so.
        if deviation.is_none() && moved {
            push_log(
                &self.log,
                "update: the checkout's remote branch moved, checking GitHub".into(),
            );
        }
        self.updates = Updates::Checking {
            job: spawn(ctx, update::check),
            automatic: true,
        };
    }

    /// Requests updates on online capable Tailscale peers whose running commit
    /// differs from the latest known upstream commit.
    fn propagate_peer_updates(&mut self, ctx: &egui::Context) {
        let Some(upstream) = self.update_watch.upstream.clone() else {
            return;
        };
        let targets: Vec<(String, SocketAddr, String)> = {
            let tailnet = self.tailnet.lock().unwrap();
            let probe_port = tailnet.port;
            tailnet
                .devices
                .iter()
                .filter_map(|d| {
                    if !d.node.online
                        || d.lan.is_some()
                        || !matches!(d.state(self.remote_port, probe_port), AppState::Ready)
                        || !update::peer_needs_update(&upstream, d.commit.as_deref(), d.can_update)
                        || self.update_watch.propagated.contains(&d.node.id)
                    {
                        return None;
                    }
                    let ip = d.node.ipv4()?;
                    Some((
                        d.node.id.clone(),
                        SocketAddr::new(ip, self.remote_port),
                        d.node.short_name().to_string(),
                    ))
                })
                .collect()
        };
        for (peer_id, addr, name) in targets {
            self.update_watch.propagated.insert(peer_id);
            if !self.remote_updates.iter().any(|job| job.addr == addr) {
                self.start_remote_update(addr, &name, ctx);
            }
        }
    }

    /// A host that reports a commit other than this build's, which hasn't
    /// led to a check yet: its name and full commit.
    fn new_deviation(&self) -> Option<(String, String)> {
        let tailnet = self.tailnet.lock().unwrap();
        tailnet.devices.iter().find_map(|d| {
            let commit = d.commit.as_deref()?;
            (update::differs(Some(commit)) && !self.update_watch.compared.contains(commit))
                .then(|| (d.node.short_name().to_string(), commit.to_string()))
        })
    }

    /// Builds and installs `commit` in the background.
    fn build_update(
        &mut self,
        ctx: &egui::Context,
        commit: String,
        summary: String,
        explicit: bool,
    ) {
        let log = self.log.clone();
        push_log(&log, format!("update: building {summary}"));
        let target_commit = commit.clone();
        let job = spawn(ctx, move || {
            update::install_from_launcher(&target_commit, explicit, move |line| {
                push_log(&log, format!("update: {}", line.trim()));
            })
        });
        self.updates = Updates::Building {
            commit,
            summary,
            job,
        };
    }

    /// Moves the update along. Called every frame.
    pub(super) fn poll_updates(&mut self, ctx: &egui::Context) {
        self.watch_updates(ctx);
        match &self.updates {
            Updates::Checking { job, automatic } => {
                let automatic = *automatic;
                let Some(result) = finished(job) else { return };
                // The fetch may have moved the remote branch. That isn't news.
                self.update_watch.remote = update::remote_stamp();
                if let Ok(check) = &result {
                    let upstream = check.upstream().to_string();
                    if self.update_watch.upstream.as_deref() != Some(upstream.as_str()) {
                        self.update_watch.upstream = Some(upstream);
                        self.update_watch.propagated.clear();
                    }
                }
                self.updates = match result {
                    Ok(check) if automatic && !matches!(check, Check::Available { .. }) => {
                        // Automatic "already current" stays out of Activity.
                        if let Check::Ahead { ours, tracking, .. } = &check {
                            push_log(
                                &self.log,
                                format!("update: this build ({ours}) is newer than {tracking}"),
                            );
                        }
                        Updates::Idle
                    }
                    Err(e) if automatic => {
                        // Usually offline. The next check, or the button, tries again.
                        push_log(&self.log, format!("update: could not check: {e:#}"));
                        Updates::Idle
                    }
                    Ok(check) => {
                        let text = match &check {
                            Check::Current(commit) => {
                                format!("Computer Link is up to date ({})", update::short(commit))
                            }
                            Check::Ahead { ours, tracking, .. } => {
                                format!("this build ({ours}) is newer than {tracking}")
                            }
                            Check::Available { summary, .. } => {
                                format!("an update is available: {summary}")
                            }
                        };
                        push_log(&self.log, format!("update: {text}"));
                        Updates::Checked(check, Instant::now())
                    }
                    Err(e) => self.failed_update("Update check failed", format!("{e:#}")),
                };
            }
            Updates::Checked(Check::Current(_) | Check::Ahead { .. }, at)
                if at.elapsed() >= SHOW_RESULT =>
            {
                self.updates = Updates::Idle;
            }
            Updates::Building {
                commit,
                summary,
                job,
            } => {
                let Some(result) = finished(job) else { return };
                let (commit, summary) = (commit.clone(), summary.clone());
                self.updates = match result {
                    Ok(LauncherInstall::Installed(exe)) => {
                        self.update_watch.postponed_reason = None;
                        self.update_watch.postponed_state = None;
                        push_log(&self.log, format!("update: installed {summary}"));
                        Updates::Installed {
                            exe,
                            restart_attempted: false,
                        }
                    }
                    Ok(LauncherInstall::Postponed(why)) => {
                        self.update_watch.postponed_state = update::postponed();
                        if self.update_watch.postponed_reason.as_deref() != Some(why.as_str()) {
                            push_log(&self.log, format!("update: postponed {summary} ({why})"));
                            self.update_watch.postponed_reason = Some(why);
                        }
                        Updates::Checked(Check::Available { commit, summary }, Instant::now())
                    }
                    Err(e) => {
                        // update.json now names the commit, so it builds by
                        // itself again only once GitHub has a newer one.
                        self.failed_update("Could not install the update", format!("{e:#}"))
                    }
                };
            }
            Updates::Restarting { exe, job } => {
                let Some(result) = finished(job) else { return };
                let exe = exe.clone();
                let message = match result {
                    Ok(()) => "restart helper exited without restarting Computer Link".to_owned(),
                    Err(e) => format!("{e:#}"),
                };
                log::warn!("automatic launcher restart failed: {message}");
                push_log(&self.log, format!("update: restart failed: {message}"));
                self.notice = Some(format!("Could not restart Computer Link: {message}"));
                self.updates = Updates::Installed {
                    exe,
                    restart_attempted: true,
                };
            }
            _ => {}
        }
        if matches!(
            self.updates,
            Updates::Installed {
                restart_attempted: false,
                ..
            }
        ) && self.idle_for_restart()
        {
            self.restart_for_update(ctx);
        }
    }

    fn open_sessions(&mut self) -> usize {
        self.sessions
            .iter_mut()
            .map(|s| s.proc.running())
            .filter(|&running| running)
            .count()
            + usize::from(self.terminal.running())
    }

    fn restart_for_update(&mut self, ctx: &egui::Context) {
        let Updates::Installed {
            exe,
            restart_attempted,
        } = &mut self.updates
        else {
            return;
        };
        *restart_attempted = true;
        let exe = exe.clone();
        let minimized = ctx.input(|i| i.viewport().minimized.unwrap_or(false));
        push_log(&self.log, "update: restarting Computer Link".into());
        let helper_exe = exe.clone();
        let job = spawn(ctx, move || {
            update::restart_launcher(&helper_exe, minimized)
        });
        self.updates = Updates::Restarting { exe, job };
    }

    fn failed_update(&self, title: &'static str, details: String) -> Updates {
        push_log(&self.log, format!("update: {title}: {details}"));
        Updates::Failed {
            title,
            details,
            show_details: false,
        }
    }

    fn check_updates(&mut self, ctx: &egui::Context) {
        if let Some(details) = update::unavailable() {
            self.updates = self.failed_update("Updates unavailable for this build", details);
            if let Updates::Failed { show_details, .. } = &mut self.updates {
                *show_details = true;
            }
            return;
        }
        push_log(&self.log, "update: checking GitHub".into());
        self.update_watch.checked = Some(Instant::now());
        self.updates = Updates::Checking {
            job: spawn(ctx, update::check),
            automatic: false,
        };
    }

    pub(super) fn updates_dialog_open(&self) -> bool {
        matches!(
            self.updates,
            Updates::Failed {
                show_details: true,
                ..
            }
        )
    }

    pub(super) fn updates_dialog(&mut self, ctx: &egui::Context) {
        let Updates::Failed {
            title,
            details,
            show_details: true,
        } = &self.updates
        else {
            return;
        };
        let ((close, retry), dismissed) = widgets::dialog(ctx, "update_details", 460.0, |ui| {
            let close = widgets::dialog_header(ui, title, true);
            ui.add(egui::Label::new(details.as_str()).wrap().selectable(true));
            let retry = ui
                .horizontal(|ui| {
                    if ui.add(Button::new("Copy details")).clicked() {
                        ctx.copy_text(details.clone());
                    }
                    ui.add(Button::new("Retry").kind(Kind::Primary)).clicked()
                })
                .inner;
            (close, retry)
        });
        if retry {
            self.check_updates(ctx);
        } else if (close || dismissed)
            && let Updates::Failed { show_details, .. } = &mut self.updates
        {
            *show_details = false;
        }
    }

    /// The header's update button and what it last found.
    pub(super) fn update_control(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        let status = |ui: &mut Ui, text: &str| {
            ui.add(egui::Label::new(RichText::new(text).color(theme::FAINT)).truncate())
        };
        let busy = |ui: &mut Ui, text: &str| {
            ui.horizontal(|ui| {
                ui.add(widgets::Spinner::default());
                status(ui, text)
            })
            .inner
        };
        match &mut self.updates {
            Updates::Idle => {
                if let Some(postponed) = &self.update_watch.postponed_state
                    && let Some(commit) = &postponed.commit
                {
                    let label = format!("Update postponed ({})", update::short(commit));
                    let why = postponed
                        .reason
                        .as_deref()
                        .unwrap_or("waiting for host resources");
                    let button = Button::new(&label).kind(Kind::Outline).height(26.0);
                    if ui
                        .add(button)
                        .on_hover_text(format!(
                            "Automatic update to {} is postponed: {why}. Click to check for updates.",
                            update::short(commit)
                        ))
                        .clicked()
                    {
                        self.check_updates(&ctx);
                    }
                } else {
                    // Checks run by themselves, so the button stays small.
                    let button = Button::icon_only(Icon::Update, "Check for updates").height(26.0);
                    if ui.add(button).clicked() {
                        self.check_updates(&ctx);
                    }
                }
            }
            Updates::Failed {
                title,
                show_details,
                ..
            } => {
                let button = Button::new("Update details")
                    .kind(Kind::Outline)
                    .height(26.0);
                if ui.add(button).on_hover_text(*title).clicked() {
                    *show_details = true;
                }
            }
            Updates::Checking { .. } => {
                busy(ui, "Checking for updates…")
                    .on_hover_text("Checking GitHub for a newer build of Computer Link.");
            }
            Updates::Checked(Check::Current(commit), _) => {
                status(ui, "Up to date").on_hover_text(format!(
                    "This is {}, the newest available build.",
                    update::short(commit)
                ));
            }
            Updates::Checked(Check::Ahead { ours, tracking, .. }, _) => {
                status(ui, "Newer than GitHub").on_hover_text(format!(
                    "This build ({ours}) has commits that aren't on {tracking}, so it's kept."
                ));
            }
            Updates::Checked(Check::Available { commit, summary }, _) => {
                let postponed_why = self.update_watch.postponed_reason.clone().or_else(|| {
                    self.update_watch
                        .postponed_state
                        .as_ref()
                        .filter(|p| p.commit.as_deref() == Some(commit.as_str()))
                        .and_then(|p| p.reason.clone())
                });
                let label = if postponed_why.is_some() {
                    format!("Update postponed ({})", update::short(commit))
                } else {
                    update_available_label(summary)
                };
                let button = Button::new(&label).kind(Kind::Outline).height(26.0);
                let hover = if update::failed_before(commit) {
                    "An earlier build of this commit failed. Click to try again, which can take \
                     several minutes."
                        .to_owned()
                } else if let Some(why) = postponed_why {
                    format!(
                        "Automatic update to {summary} is postponed: {why}. Click to build it \
                         now, which can take several minutes."
                    )
                } else {
                    "Click to build this update. This can take several minutes.".to_owned()
                };
                let response = ui.add(button).on_hover_text(format!(
                    "{hover} Update both computers together to keep their builds compatible."
                ));
                if response.clicked() {
                    let (commit, summary) = (commit.clone(), summary.clone());
                    self.build_update(&ctx, commit, summary, true);
                }
            }
            Updates::Building { summary, .. } => {
                busy(ui, &format!("Building {summary}…")).on_hover_text(
                    "Build progress is under Activity. Computer Link restarts once your sessions and transfers finish.",
                );
            }
            Updates::Installed {
                restart_attempted: true,
                ..
            } => {
                if ui
                    .add(
                        Button::new("Retry restart")
                            .kind(Kind::Outline)
                            .height(26.0),
                    )
                    .clicked()
                    && self.idle_for_restart()
                {
                    self.restart_for_update(&ctx);
                }
            }
            Updates::Installed { .. } => {
                status(ui, "Update ready").on_hover_text(
                    "Computer Link restarts after your sessions and transfers finish.",
                );
            }
            Updates::Restarting { .. } => {
                busy(ui, "Restarting…")
                    .on_hover_text("Restarting Computer Link onto the new build.");
            }
        }
    }
}
