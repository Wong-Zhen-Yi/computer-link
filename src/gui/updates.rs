//! "Check for updates" (the arrow-into-tray icon) in the launcher header: checks GitHub, builds and
//! installs a newer commit in the background, then restarts the launcher on it.
//!
//! The launcher also keeps itself current without a click, because it is
//! usually opened without a terminal (autostart, the tray, the Chrome
//! extension), where a plain `cl`'s check doesn't run:
//!
//! - It fetches when it opens, every [`CHECK_EVERY`] after, and as soon as
//!   the source checkout's copy of the remote branch moves (a push or pull
//!   there). Fetches run even while a session or full-screen program is up,
//!   so new commits are already known when that ends.
//! - A newer commit builds by itself once nothing is connected through this
//!   computer, at low priority. The button builds it straight away.
//! - Installing runs `cl config` from the new program ([`update::reconfigure`]).
//! - When its program file is replaced, by this or by `cl update` or
//!   `cl config`, it restarts onto the new one once no session is open
//!   from here. The background host does the same for itself.
//! - Builds and restarts wait while something is connected through this
//!   computer or a full-screen program, usually a game, is in front
//!   ([`fullscreen_app`]).

use std::collections::HashSet;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::time::{Duration, Instant, SystemTime};

use anyhow::Result;
use eframe::egui::{self, RichText, Ui};

use super::task::{BgTask, PollState};
use super::widgets::{Button, Icon, Kind};
use super::{AppState, Gui, push_log, theme};
use crate::client::UpdateOutcome;
use crate::update::{self, Check};

/// Header label while a newer commit is known.
fn update_available_label(waiting_for_idle: bool, summary: &str) -> String {
    if waiting_for_idle {
        "Updates when idle".into()
    } else {
        format!("Update to {summary}")
    }
}

/// How long "Up to date" shows before the button comes back.
const SHOW_RESULT: Duration = Duration::from_secs(10);
/// How often an open launcher fetches to look for a newer commit.
/// Matches the background host's upstream fetch interval.
const CHECK_EVERY: Duration = Duration::from_secs(10 * 60);
/// How often it looks at its program file and the checkout's remote branch,
/// which costs only a few file reads.
const LOOK_EVERY: Duration = Duration::from_secs(3);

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
    /// Whether [`Gui::idle_for_update`] held when the launcher last looked.
    idle: bool,
    /// Whether Activity already said a found update is waiting to build
    /// until the session or full-screen program ends.
    told_waiting: bool,
    /// Commits other hosts reported that differ from this build and already
    /// led to a check, so each one checks once instead of on every look.
    compared: HashSet<String>,
    /// The latest full upstream commit seen from `update::check`.
    upstream: Option<String>,
    /// Tailscale peer IDs already sent an automatic update request for
    /// `upstream` (used when background hosting is not running).
    propagated: HashSet<String>,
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
        matches!(self.updates, Updates::Installed(_) | Updates::Restarting)
    }

    /// Whether nothing is connected through this computer and no
    /// full-screen program is in front, so an update may build and
    /// restart without getting in anyone's way. Fetches still run when
    /// this is false.
    fn idle_for_update(&mut self) -> bool {
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        if matches!(self.host, crate::hosting::State::Busy(_)) {
            return false;
        }
        #[cfg(not(any(target_os = "linux", windows)))]
        if self.is_hosting() {
            return false;
        }
        if self.open_sessions() > 0
            || !self.active_host_transfers().is_empty()
            || self.backups.running().is_some()
            || !self.remote_updates.is_empty()
        {
            return false;
        }
        !update::fullscreen_app()
    }

    /// Whether a plain `cl` may restart this launcher without asking:
    /// nothing it runs would end, meaning no session, backup or update build.
    /// One already restarting for an update agrees too.
    pub(super) fn idle_for_restart(&mut self) -> bool {
        #[cfg(not(any(target_os = "linux", windows)))]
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
        let idle = self.idle_for_update();
        self.update_watch.idle = idle;
        if self.update_watch.program.is_none() {
            self.update_watch.program = update::Program::running().ok();
        }

        // Something installed a new program over this one: restart onto it.
        let checking = matches!(self.updates, Updates::Idle | Updates::Checked(..));
        if checking
            && let Some(program) = &self.update_watch.program
            && program.replaced()
        {
            push_log(
                &self.log,
                "update: a new version of Computer Link was installed".into(),
            );
            self.updates = Updates::Installed(program.path().to_path_buf());
            return;
        }

        // A newer commit found earlier builds once nothing is connected.
        if let Updates::Checked(Check::Available { commit, summary }, _) = &self.updates
            && !update::failed_before(commit)
        {
            let (commit, summary) = (commit.clone(), summary.clone());
            if idle {
                self.update_watch.told_waiting = false;
                self.build_update(ctx, commit, summary);
                return;
            }
            if !self.update_watch.told_waiting {
                let why = if update::fullscreen_app() {
                    "waiting until the full-screen program closes to build it"
                } else {
                    "waiting until nothing is connected to build it"
                };
                push_log(&self.log, format!("update: {why}"));
                self.update_watch.told_waiting = true;
            }
        } else {
            self.update_watch.told_waiting = false;
        }

        // When background hosting is off (e.g. macOS or client-only setups),
        // propagate the latest upstream commit to other online devices here.
        if !self.is_hosting()
            && !matches!(
                self.updates,
                Updates::Checked(Check::Available { .. }, _)
                    | Updates::Building { .. }
                    | Updates::Installed(_)
                    | Updates::Restarting
            )
        {
            self.propagate_peer_updates(ctx);
        }

        // Fetch on schedule even while busy, so new commits are downloaded
        // before the session or full-screen program ends. Build and restart
        // stay idle-gated above and in [`poll_updates`].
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
        let first = self.update_watch.checked.replace(Instant::now()).is_none();
        // A build that can't update itself never will, so say why once.
        if let Some(why) = update::unavailable() {
            push_log(&self.log, format!("update: {why}"));
            if first {
                self.notice
                    .get_or_insert(format!("Computer Link can't update itself: {why}"));
            }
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
                        || !matches!(
                            d.state(self.remote_port, probe_port),
                            AppState::Ready | AppState::Busy
                        )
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
    fn build_update(&mut self, ctx: &egui::Context, commit: String, summary: String) {
        let log = self.log.clone();
        push_log(&log, format!("update: building {summary}"));
        let job = spawn(ctx, move || {
            update::install_from_launcher(&commit, move |line| {
                push_log(&log, format!("update: {}", line.trim()));
            })
        });
        self.updates = Updates::Building { summary, job };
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
                        // update.json now names the commit, so it builds by
                        // itself again only once GitHub has a newer one.
                        self.notice = Some(format!("Could not update: {e:#}"));
                        Updates::Idle
                    }
                };
            }
            _ => {}
        }
        // Checked every LOOK_EVERY, so a new window never opens over a game
        // or a remote session.
        if matches!(self.updates, Updates::Installed(_))
            && self.update_watch.idle
            && self.idle_for_update()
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
        let Updates::Installed(exe) = &self.updates else {
            return;
        };
        let minimized = ctx.input(|i| i.viewport().minimized.unwrap_or(false));
        self.updates = match update::restart_launcher(exe, minimized) {
            Ok(()) => {
                push_log(&self.log, "update: restarting Computer Link".into());
                Updates::Restarting
            }
            Err(e) => {
                self.notice = Some(format!(
                    "Computer Link was updated but could not restart: {e:#}. Close it and reopen Computer Link."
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
                // Checks run by themselves, so the button stays small.
                let button = Button::icon_only(Icon::Update, "Check for updates").height(26.0);
                if ui.add(button).clicked() {
                    // A new check replaces the last one's error.
                    if self
                        .notice
                        .as_deref()
                        .is_some_and(|n| n.starts_with("Could not"))
                    {
                        self.notice = None;
                    }
                    push_log(&self.log, "update: checking GitHub".into());
                    self.update_watch.checked = Some(Instant::now());
                    self.updates = Updates::Checking {
                        job: spawn(&ctx, update::check),
                        automatic: false,
                    };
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
                let waiting = !self.update_watch.idle;
                let label = update_available_label(waiting, summary);
                let button = Button::new(&label).kind(Kind::Outline).height(26.0);
                let hover = if update::failed_before(commit) {
                    "An earlier build of this commit failed. Click to try again, which can take \
                     several minutes."
                        .to_owned()
                } else if waiting {
                    format!(
                        "New commit fetched ({summary}). Computer Link builds it by itself once \
                         nothing is connected. Click to build it now, which can take several minutes."
                    )
                } else {
                    "Computer Link builds this by itself once nothing is connected. Click to build it \
                     now, which can take several minutes. Computer Link restarts when no session is \
                     open from here, and hosting restarts once nobody is connected."
                        .to_owned()
                };
                let response = ui.add(button).on_hover_text(hover);
                if response.clicked() {
                    let (commit, summary) = (commit.clone(), summary.clone());
                    self.build_update(&ctx, commit, summary);
                }
            }
            Updates::Building { summary, .. } => {
                busy(ui, &format!("Building {summary}…")).on_hover_text(
                    "Build progress is under Activity. Computer Link restarts when the build is done, \
                     nothing is connected and no full-screen program is in front.",
                );
            }
            Updates::Installed(_) => {
                let open = self.open_sessions();
                let button = Button::new("Restart to update")
                    .kind(Kind::Outline)
                    .height(26.0);
                let ending = if open == 0 {
                    "The update is installed. Click to restart onto it now.".to_owned()
                } else {
                    format!(
                        "The update is installed. Restarting ends {open} open session{}.",
                        if open == 1 { "" } else { "s" }
                    )
                };
                if ui.add(button).on_hover_text(ending).clicked() {
                    self.restart_for_update(&ctx);
                }
            }
            Updates::Restarting => {
                busy(ui, "Restarting…")
                    .on_hover_text("Restarting Computer Link onto the new build.");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::update_available_label;

    #[test]
    fn update_available_label_shows_idle_wait() {
        assert_eq!(update_available_label(true, "abc1234"), "Updates when idle");
        assert_eq!(
            update_available_label(false, "abc1234"),
            "Update to abc1234"
        );
    }
}
