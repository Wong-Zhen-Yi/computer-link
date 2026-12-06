//! Scheduled folder backups: folders the launcher syncs to a host on a
//! schedule while it is open.
//!
//! A backup is an ordinary one-way push (`sync::once`) that never deletes,
//! so files removed here stay on the host. Backups run in the launcher's own
//! runtime, one at a time, and only in the launcher (not in a window opened
//! for one session). The list and when each last ran are kept in
//! `backups.json` in the data folder, so a backup that came due while the
//! launcher was closed runs soon after it opens.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use eframe::egui::{self, Align, Layout, Margin, RichText, Ui, vec2};
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

use super::widgets::{self, Button, Icon};
use super::{AppState, Gui, push_log, theme};
use crate::settings::{atomic_write, data_dir};
use crate::sync;

const FILE: &str = "backups.json";
/// How long a failed backup waits before trying again.
const RETRY: i64 = 15 * 60;
/// How often the launcher looks for a backup that is due.
const LOOK_EVERY: Duration = Duration::from_secs(5);
/// The height of a row in the backups card.
pub(super) const ROW: f32 = 52.0;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) enum Every {
    Hour,
    SixHours,
    #[default]
    Day,
    Week,
}

impl Every {
    pub(super) const ALL: [Self; 4] = [Self::Hour, Self::SixHours, Self::Day, Self::Week];

    fn secs(self) -> i64 {
        match self {
            Self::Hour => 60 * 60,
            Self::SixHours => 6 * 60 * 60,
            Self::Day => 24 * 60 * 60,
            Self::Week => 7 * 24 * 60 * 60,
        }
    }

    pub(super) fn label(self) -> &'static str {
        match self {
            Self::Hour => "Every hour",
            Self::SixHours => "Every 6 hours",
            Self::Day => "Every day",
            Self::Week => "Every week",
        }
    }
}

/// How a backup's last attempt ended.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Outcome {
    pub at: i64,
    pub ok: bool,
    /// `sync`'s summary line, or why it failed.
    pub text: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Backup {
    pub id: u64,
    /// The device's name, as the launcher selects it.
    pub device: String,
    /// The folder on this computer.
    pub folder: PathBuf,
    /// The folder on the host, as `cl sync` takes it. `None` is a folder
    /// named like `folder` in the host's received-files folder.
    pub remote: Option<String>,
    pub every: Every,
    /// When the last backup that finished without errors started.
    pub last_ok: Option<i64>,
    pub outcome: Option<Outcome>,
}

impl Backup {
    /// Whether the backup should run at `now`: its interval has passed since
    /// the last good run, and a failure is at least `RETRY` old.
    pub(super) fn due(&self, now: i64) -> bool {
        // A clock set back makes a time in the future, which counts as long ago.
        let passed = |at: i64, secs: i64| at > now || now - at >= secs;
        let interval = self.last_ok.is_none_or(|at| passed(at, self.every.secs()));
        let retry = match &self.outcome {
            Some(o) if !o.ok => passed(o.at, RETRY),
            _ => true,
        };
        interval && retry
    }

    pub(super) fn name(&self) -> String {
        self.folder
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| self.folder.display().to_string())
    }
}

/// The saved backups and the one running.
#[derive(Default)]
pub(super) struct Backups {
    pub list: Vec<Backup>,
    running: Option<(u64, oneshot::Receiver<Result<sync::Report>>)>,
    /// When the running backup started.
    started: i64,
    /// Backups asked to run now, ahead of their schedule.
    pub now: Vec<u64>,
    last_look: Option<Instant>,
    /// Why each due backup is waiting, such as its device being offline.
    pub waiting: HashMap<u64, String>,
    loaded: bool,
}

impl Backups {
    pub(super) fn running(&self) -> Option<u64> {
        self.running.as_ref().map(|(id, _)| *id)
    }
}

pub(super) fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn path() -> Result<PathBuf> {
    Ok(data_dir()?.join(FILE))
}

fn load(path: &Path) -> Result<Vec<Backup>> {
    match std::fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .with_context(|| format!("could not read the backups in {}", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e).with_context(|| format!("could not open {}", path.display())),
    }
}

fn store(path: &Path, list: &[Backup]) -> Result<()> {
    atomic_write(path, |file| {
        serde_json::to_writer_pretty(file, list)?;
        Ok(())
    })
}

/// `last` as "just now", "5 min ago", "3 h ago" or "2 days ago".
pub(super) fn ago(at: i64, now: i64) -> String {
    let secs = (now - at).max(0);
    match secs {
        0..60 => "just now".into(),
        60..3600 => format!("{} min ago", secs / 60),
        3600..86400 => format!("{} h ago", secs / 3600),
        _ => match secs / 86400 {
            1 => "1 day ago".into(),
            days => format!("{days} days ago"),
        },
    }
}

impl Gui {
    /// Reads the saved backups the first time it is called.
    fn load_backups(&mut self) {
        if self.backups.loaded {
            return;
        }
        self.backups.loaded = true;
        match path().and_then(|p| load(&p)) {
            Ok(list) => self.backups.list = list,
            Err(e) => self.notice = Some(format!("{e:#}")),
        }
    }

    pub(super) fn save_backups(&mut self) {
        if let Err(e) = path().and_then(|p| store(&p, &self.backups.list)) {
            self.notice = Some(format!("{e:#}"));
        }
    }

    /// Adds a backup of each folder to `device`, into `into` on it (its
    /// received-files folder when unset), or changes the schedule of one
    /// that already exists. New backups run right away.
    pub(super) fn add_backups(
        &mut self,
        device: &str,
        folders: &[PathBuf],
        into: Option<&str>,
        every: Every,
    ) {
        self.load_backups();
        for folder in folders {
            let remote = crate::sync::remote_subfolder(folder, into);
            if let Some(existing) = self
                .backups
                .list
                .iter_mut()
                .find(|b| b.device == device && &b.folder == folder && b.remote == remote)
            {
                existing.every = every;
                continue;
            }
            let id = self.backups.list.iter().map(|b| b.id).max().unwrap_or(0) + 1;
            self.backups.list.push(Backup {
                id,
                device: device.to_owned(),
                folder: folder.clone(),
                remote,
                every,
                last_ok: None,
                outcome: None,
            });
        }
        self.save_backups();
        self.backups.last_look = None;
    }

    pub(super) fn remove_backup(&mut self, id: u64) {
        if self.backups.running() == Some(id) {
            // Dropping the receiver doesn't stop the copy, which finishes
            // in the background; its result is ignored.
            self.backups.running = None;
        }
        self.backups.list.retain(|b| b.id != id);
        self.backups.now.retain(|&n| n != id);
        self.backups.waiting.remove(&id);
        self.save_backups();
    }

    pub(super) fn set_backup_every(&mut self, id: u64, every: Every) {
        if let Some(b) = self.backups.list.iter_mut().find(|b| b.id == id) {
            b.every = every;
            self.save_backups();
        }
    }

    pub(super) fn backup_now(&mut self, id: u64) {
        if !self.backups.now.contains(&id) {
            self.backups.now.push(id);
        }
        self.backups.last_look = None;
    }

    /// Collects a finished backup, and starts the next one that is due and
    /// whose device is hosting. Runs in the launcher only.
    pub(super) fn run_backups(&mut self, ctx: &egui::Context) {
        self.load_backups();
        self.finish_backup();
        if self.backups.running.is_some()
            || self
                .backups
                .last_look
                .is_some_and(|t| t.elapsed() < LOOK_EVERY)
        {
            return;
        }
        self.backups.last_look = Some(Instant::now());
        let now = now();
        let devices = self.tailnet.lock().unwrap().devices.clone();
        let probe_port = self.tailnet.lock().unwrap().port;
        let mut waiting = HashMap::new();
        let mut start = None;
        let mut need_refresh = false;
        for backup in &self.backups.list {
            if !(backup.due(now) || self.backups.now.contains(&backup.id)) {
                continue;
            }
            if !backup.folder.is_dir() {
                waiting.insert(backup.id, "The folder is unavailable".into());
                continue;
            }
            let device = devices
                .iter()
                .find(|d| d.node.short_name() == backup.device);
            let state = device.map(|d| d.state(self.remote_port, probe_port));
            match state {
                // Sync connections don't need the desktop, so a busy host works.
                Some(AppState::Ready | AppState::Busy) => {}
                // Not in the list: perhaps typed as an address. Just try.
                None if !devices.is_empty() => {}
                Some(AppState::Offline) => {
                    waiting.insert(
                        backup.id,
                        format!("Waiting for {} to come online", backup.device),
                    );
                    need_refresh = true;
                    continue;
                }
                Some(AppState::Checking) | None => {
                    waiting.insert(backup.id, format!("Checking {}", backup.device));
                    need_refresh = true;
                    continue;
                }
                Some(_) => {
                    waiting.insert(backup.id, format!("Waiting for {} to host", backup.device));
                    need_refresh = true;
                    continue;
                }
            }
            if start.is_none() {
                start = Some(backup.clone());
            } else {
                waiting.insert(backup.id, "Waiting for another backup".into());
            }
        }
        self.backups.waiting = waiting;
        if need_refresh {
            // The window may be minimized, so `ui` isn't refreshing devices.
            self.refresh(ctx.clone(), false);
        }
        if let Some(backup) = start {
            self.start_backup(ctx, backup);
        }
    }

    fn start_backup(&mut self, ctx: &egui::Context, backup: Backup) {
        self.backups.now.retain(|&n| n != backup.id);
        let job = sync::Job::default();
        let options = sync::Options::new(
            backup.device.clone(),
            self.remote_port,
            self.route_to(&backup.device),
            &backup.folder,
            backup.remote.as_deref(),
            false,
            job,
        );
        let options = match options {
            Ok(options) => options,
            Err(e) => {
                self.record(backup.id, now(), Err(e));
                return;
            }
        };
        push_log(
            &self.log,
            format!("backup: {} to {}", backup.name(), backup.device),
        );
        let (done, result) = oneshot::channel();
        let ctx = ctx.clone();
        self.rt.spawn(async move {
            let _ = done.send(sync::once(&options).await);
            ctx.request_repaint();
        });
        self.backups.running = Some((backup.id, result));
        self.backups.started = now();
    }

    fn finish_backup(&mut self) {
        let Some((id, result)) = &mut self.backups.running else {
            return;
        };
        let report = match result.try_recv() {
            Err(oneshot::error::TryRecvError::Empty) => return,
            Ok(report) => report,
            Err(e) => Err(e.into()),
        };
        let id = *id;
        self.backups.running = None;
        let started = self.backups.started;
        self.record(id, started, report);
    }

    /// Saves how the backup that started at `started` ended.
    fn record(&mut self, id: u64, started: i64, report: Result<sync::Report>) {
        let Some(backup) = self.backups.list.iter_mut().find(|b| b.id == id) else {
            return;
        };
        let (ok, text) = match report {
            Ok(r) => (r.failed.is_empty(), format!("{} over {}", r.summary, r.via)),
            Err(e) => (false, format!("{e:#}")),
        };
        push_log(&self.log, format!("backup: {}: {text}", backup.name()));
        if ok {
            backup.last_ok = Some(started);
        }
        backup.outcome = Some(Outcome {
            at: now(),
            ok,
            text,
        });
        self.save_backups();
    }
}

/// What a row in the backups card asked for.
enum Action {
    Remove,
    Now,
    Every(Every),
}

impl Backup {
    /// When the backup runs next by itself, or `None` when it is due.
    fn next_at(&self, now: i64) -> Option<i64> {
        if self.due(now) {
            return None;
        }
        let interval = self.last_ok.map(|at| at + self.every.secs());
        let retry = match &self.outcome {
            Some(o) if !o.ok => Some(o.at + RETRY),
            _ => None,
        };
        interval.max(retry)
    }

    fn destination(&self) -> String {
        match &self.remote {
            Some(remote) => format!("{}: {remote}", self.device),
            None => format!("{} in its received-files folder", self.name()),
        }
    }
}

/// `at` as "in 5 min", "in 3 h" or "in 2 days".
fn until(at: i64, now: i64) -> String {
    let secs = (at - now).max(60);
    match secs {
        0..3600 => format!("in {} min", secs / 60),
        3600..86400 => format!("in {} h", secs / 3600),
        _ => match secs / 86400 {
            1 => "in 1 day".into(),
            days => format!("in {days} days"),
        },
    }
}

impl Gui {
    /// Backs up the folders queued on the Send files card to `device`,
    /// into its Save to folder, and takes them off the queue.
    pub(super) fn back_up_queued(&mut self, device: &str, every: Every) {
        let (folders, files): (Vec<PathBuf>, Vec<PathBuf>) =
            self.outgoing.drain(..).partition(|p| p.is_dir());
        self.outgoing = files;
        let into = self.send_folders.get(device).cloned();
        self.add_backups(device, &folders, into.as_deref(), every);
    }

    /// The scheduled backups, with what each did last.
    pub(super) fn backups_card(&mut self, ui: &mut Ui) {
        let now = now();
        let running = self.backups.running();
        let mut action = None;
        widgets::card(ui, None, |ui| {
            let count = self.backups.list.len();
            widgets::card_header(
                ui,
                Some(Icon::Refresh),
                "Backups",
                |ui| {
                    if ui.available_width() > 360.0 {
                        let hint =
                            "Run while Computer Link is open. Nothing is deleted on the host";
                        ui.label(RichText::new(hint).small().color(theme::FAINT));
                    }
                },
                |ui| {
                    ui.label(RichText::new(count.to_string()).color(theme::FAINT));
                },
            );
            for (i, backup) in self.backups.list.iter().enumerate() {
                if i > 0 {
                    widgets::rule(ui);
                }
                let state = State {
                    running: running == Some(backup.id),
                    asked: self.backups.now.contains(&backup.id),
                    waiting: self.backups.waiting.get(&backup.id).map(String::as_str),
                };
                if let Some(a) = backup_row(ui, backup, &state, now) {
                    action = Some((backup.id, a));
                }
            }
        });
        match action {
            Some((id, Action::Remove)) => self.remove_backup(id),
            Some((id, Action::Now)) => self.backup_now(id),
            Some((id, Action::Every(every))) => self.set_backup_every(id, every),
            None => {}
        }
    }
}

/// What the launcher is doing with one backup right now.
struct State<'a> {
    running: bool,
    /// "Back up now" was clicked and it hasn't started yet.
    asked: bool,
    /// Why it is due but not running.
    waiting: Option<&'a str>,
}

/// One backup's row: its folder and destination, what it last did, and its
/// controls.
fn backup_row(ui: &mut Ui, backup: &Backup, state: &State, now: i64) -> Option<Action> {
    let (status, color) = if state.running {
        ("Backing up now…".to_owned(), theme::TEXT)
    } else if let Some(why) = state.waiting {
        (why.to_owned(), theme::AMBER)
    } else if state.asked {
        ("Starting…".to_owned(), theme::TEXT)
    } else {
        match &backup.outcome {
            Some(o) if o.ok => (
                format!("Backed up {} · {}", ago(o.at, now), o.text),
                theme::MUTED,
            ),
            Some(o) => (format!("Failed {}: {}", ago(o.at, now), o.text), theme::RED),
            None => ("Not backed up yet".to_owned(), theme::MUTED),
        }
    };
    let dot = match (&backup.outcome, state.running || state.asked) {
        (_, true) => theme::ACCENT,
        _ if state.waiting.is_some() => theme::AMBER,
        (Some(o), _) if o.ok => theme::GREEN,
        (Some(_), _) => theme::RED,
        (None, _) => theme::FAINT,
    };
    let mut details = vec![
        backup.folder.display().to_string(),
        format!("to {}", backup.destination()),
        backup.every.label().to_owned(),
    ];
    if let Some(o) = &backup.outcome {
        details.push(format!("Last try {}: {}", ago(o.at, now), o.text));
    }
    if let Some(at) = backup.last_ok {
        details.push(format!("Last good backup started {}", ago(at, now)));
    }
    if let Some(at) = backup.next_at(now) {
        details.push(format!("Next backup {}", until(at, now)));
    }

    let mut action = None;
    egui::Frame::new()
        .inner_margin(Margin::symmetric(14, 0))
        .show(ui, |ui| {
            let width = ui.available_width();
            ui.allocate_ui_with_layout(
                vec2(width, ROW),
                Layout::right_to_left(Align::Center),
                |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    let remove = Button::icon_only(Icon::Close, "Remove backup").height(28.0);
                    if ui
                        .add(remove)
                        .on_hover_text(
                            "Stop backing up this folder. Files already on the host stay",
                        )
                        .clicked()
                    {
                        action = Some(Action::Remove);
                    }
                    let now_button = Button::new("Back up now").height(28.0);
                    if ui
                        .add_enabled(!state.running && !state.asked, now_button)
                        .clicked()
                    {
                        action = Some(Action::Now);
                    }
                    let mut every = backup.every;
                    // Wide enough for the longest choice, so none is cut off.
                    let widest = Every::ALL
                        .iter()
                        .map(|e| widgets::text_width(ui, e.label(), theme::regular(13.0)))
                        .fold(0.0, f32::max);
                    egui::ComboBox::from_id_salt(("backup_every", backup.id))
                        .width(widest + 36.0)
                        .selected_text(every.label())
                        .show_ui(ui, |ui| {
                            for choice in Every::ALL {
                                ui.selectable_value(&mut every, choice, choice.label());
                            }
                        });
                    if every != backup.every {
                        action = Some(Action::Every(every));
                    }
                    ui.add_space(8.0);
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        ui.add_space(2.0);
                        if state.running {
                            ui.add(egui::Spinner::new().size(10.0).color(dot));
                        } else {
                            widgets::dot(ui, dot);
                        }
                        ui.add_space(6.0);
                        ui.vertical(|ui| {
                            ui.add_space(7.0);
                            ui.spacing_mut().item_spacing.y = 2.0;
                            let title = format!("{} to {}", backup.name(), backup.device);
                            ui.add(
                                egui::Label::new(RichText::new(title).font(theme::semibold(13.0)))
                                    .truncate(),
                            )
                            .on_hover_text(details.join("\n"));
                            ui.add(
                                egui::Label::new(
                                    RichText::new(status)
                                        .font(theme::regular(11.5))
                                        .color(color),
                                )
                                .truncate(),
                            )
                            .on_hover_text(details.join("\n"));
                        });
                    });
                },
            );
        });
    action
}

#[cfg(test)]
mod tests {
    use super::*;

    fn backup(last_ok: Option<i64>, outcome: Option<(i64, bool)>) -> Backup {
        Backup {
            id: 1,
            device: "studio".into(),
            folder: "/home/me/Photos".into(),
            remote: None,
            every: Every::Day,
            last_ok,
            outcome: outcome.map(|(at, ok)| Outcome {
                at,
                ok,
                text: String::new(),
            }),
        }
    }

    #[test]
    fn runs_when_the_interval_has_passed() {
        let day = Every::Day.secs();
        let now = 10 * day;
        assert!(backup(None, None).due(now));
        assert!(!backup(Some(now - day + 60), Some((now - day + 90, true))).due(now));
        assert!(backup(Some(now - day), Some((now - day + 30, true))).due(now));
    }

    #[test]
    fn waits_after_a_failure() {
        let day = Every::Day.secs();
        let now = 10 * day;
        assert!(!backup(Some(now - 2 * day), Some((now - 60, false))).due(now));
        assert!(backup(Some(now - 2 * day), Some((now - RETRY, false))).due(now));
        assert!(!backup(None, Some((now - 60, false))).due(now));
    }

    #[test]
    fn a_clock_set_back_does_not_stop_backups() {
        let now = 1_000_000;
        assert!(backup(Some(now + 3600), None).due(now));
    }

    #[test]
    fn keeps_backups_across_restarts() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(FILE);
        assert!(load(&file).unwrap().is_empty());
        store(&file, &[backup(Some(5), Some((6, true)))]).unwrap();
        let list = load(&file).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].last_ok, Some(5));
        assert_eq!(list[0].every, Every::Day);
    }

    #[test]
    fn says_how_long_ago() {
        assert_eq!(ago(100, 130), "just now");
        assert_eq!(ago(0, 300), "5 min ago");
        assert_eq!(ago(0, 3 * 3600 + 5), "3 h ago");
        assert_eq!(ago(0, 86400), "1 day ago");
        assert_eq!(ago(0, 3 * 86400), "3 days ago");
    }
}
