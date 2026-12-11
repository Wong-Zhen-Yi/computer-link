//! The Jobs dialog (gear menu, and **Jobs…** beside a device's Power):
//! starting, following, stopping and collecting `cl job` jobs. It shows
//! every job started from this computer, whoever started it: this dialog,
//! a terminal or a coding agent.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::Result;
use eframe::egui::{self, Align2, Color32, Key, Margin, Modifiers, RichText, Sense, Ui, pos2};

use super::backups::{ago, now};
use super::task::{BgTask, PollState};
use super::theme;
use super::widgets::{self, Button, Kind};
use crate::jobs::{self, Job, State};
use crate::lan::Route;
use crate::sync;

/// How often a running job is asked about while the dialog shows it.
const POLL: Duration = Duration::from_secs(4);
/// How long to wait after a computer didn't answer.
const RETRY: Duration = Duration::from_secs(15);
/// How many lines of a job's output are shown.
const LINES: u32 = 200;
const ROW: f32 = 46.0;

/// A computer that can be given a job.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Target {
    pub name: String,
    pub windows: bool,
}

/// What the dialog needs to know from the launcher.
pub(super) struct Env<'a> {
    pub targets: &'a [Target],
    /// The port hosts listen on.
    pub port: u16,
    /// How to reach a device for its files.
    pub route: &'a dyn Fn(&str) -> Route,
}

#[derive(Clone, Debug, Default, PartialEq)]
enum Page {
    #[default]
    List,
    New,
    Job(String),
}

/// What asking about a job found.
struct Look {
    id: String,
    job: Result<Job>,
    log: Option<Result<String>>,
}

/// Something the user asked for, and how it went.
enum Done {
    Started(Result<Job>),
    Stopped(Result<Job>),
    Pulled(PathBuf, Result<sync::Report>),
}

struct Log {
    id: String,
    text: String,
    /// The job had ended, so there is no more to come.
    whole: bool,
}

#[derive(Default)]
pub(super) struct Dialog {
    open: bool,
    page: Page,
    list: Vec<Job>,
    // The new job.
    device: String,
    command: String,
    folder: String,
    /// Put the cursor in the command box on the next frame.
    focus: bool,
    act: BgTask<Done>,
    look: BgTask<Look>,
    /// The job `look` is asking about.
    looking: String,
    next_look: Option<Instant>,
    log: Option<Log>,
    /// Asking whether to stop the job shown.
    confirm_stop: bool,
    /// Why the last look failed.
    unheard: Option<String>,
    message: Option<Result<String, String>>,
    /// Where results were last copied to.
    results: Option<PathBuf>,
}

impl super::Gui {
    pub(super) fn open_jobs(&mut self) {
        let device = if self.manual_target {
            String::new()
        } else {
            self.selection.device.clone()
        };
        self.jobs.open(&device);
    }

    pub(super) fn jobs_window(&mut self, ctx: &egui::Context, devices: &[super::Device]) {
        // SSH reaches them over Tailscale only.
        let targets: Vec<Target> = devices
            .iter()
            .filter(|d| d.node.online && d.lan.is_none() && !d.node.is_self)
            .map(|d| Target {
                name: d.node.short_name().to_owned(),
                windows: d.node.os.eq_ignore_ascii_case("windows"),
            })
            .collect();
        let mut dialog = std::mem::take(&mut self.jobs);
        let env = Env {
            targets: &targets,
            port: self.remote_port,
            route: &|device| self.route_to(device),
        };
        dialog.show(self.rt.handle(), ctx, &env);
        self.jobs = dialog;
    }
}

impl Dialog {
    /// Opens the list of jobs, with `device` picked for a new one.
    pub(super) fn open(&mut self, device: &str) {
        self.open = true;
        self.go(Page::List);
        if !device.is_empty() {
            self.device = device.to_owned();
        }
        self.reload();
    }

    /// Whether ending the launcher would cut something short.
    pub(super) fn busy(&self) -> bool {
        self.act.is_running()
    }

    fn go(&mut self, page: Page) {
        self.focus = page == Page::New;
        self.page = page;
        self.confirm_stop = false;
        self.unheard = None;
        self.message = None;
        self.results = None;
        self.next_look = None;
    }

    fn reload(&mut self) {
        match jobs::list() {
            Ok(list) => self.list = list,
            Err(e) => self.message = Some(Err(format!("{e:#}"))),
        }
    }

    pub(super) fn show(&mut self, rt: &tokio::runtime::Handle, ctx: &egui::Context, env: &Env) {
        self.collect();
        if !self.open {
            return;
        }
        self.keep_up(rt, ctx);
        let mut close = false;
        let ((), dismissed) = widgets::dialog(ctx, "jobs", 640.0, |ui| {
            let height = (ctx.content_rect().height() - 190.0).max(140.0);
            match self.page.clone() {
                Page::List => {
                    close = widgets::dialog_header(ui, "Jobs", true);
                    self.list_page(ui, env, height);
                }
                Page::New => {
                    let back = self.back(ui);
                    close = widgets::dialog_header(ui, "New job", true);
                    self.new_page(ui, rt, env, height);
                    if back {
                        self.go(Page::List);
                    }
                }
                Page::Job(id) => {
                    let back = self.back(ui);
                    close = widgets::dialog_header(ui, &id, true);
                    match self.list.iter().find(|job| job.id == id).cloned() {
                        Some(job) => self.job_page(ui, rt, env, &job, height),
                        None => help(ui, "This job is no longer in the list."),
                    }
                    if back {
                        self.go(Page::List);
                    }
                }
            }
        });
        if close || dismissed {
            self.open = false;
        }
    }

    /// Escape goes back to the list instead of closing the dialog.
    fn back(&self, ui: &mut Ui) -> bool {
        ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape))
    }

    /// Takes in what has finished in the background.
    fn collect(&mut self) {
        match self.look.poll_state() {
            PollState::Ready(look) => self.looked(look),
            PollState::Closed => self.next_look = Some(Instant::now() + RETRY),
            PollState::Pending => {}
        }
        match self.act.poll_state() {
            PollState::Ready(done) => self.done(done),
            PollState::Closed => {
                self.message = Some(Err("This was interrupted. Try again.".into()));
            }
            PollState::Pending => {}
        }
    }

    fn looked(&mut self, look: Look) {
        let shown = self.page == Page::Job(look.id.clone());
        self.looking.clear();
        let mut wait = POLL;
        match look.job {
            Ok(job) => {
                let ended = job.state.is_final() || job.state == State::Lost;
                match look.log {
                    Some(Ok(text)) if shown => {
                        self.log = Some(Log {
                            id: look.id,
                            text,
                            whole: ended,
                        });
                        self.unheard = None;
                    }
                    Some(Err(e)) if shown => {
                        self.unheard = Some(format!("{e:#}"));
                        wait = RETRY;
                    }
                    _ if shown => self.unheard = None,
                    _ => {}
                }
                self.replace(job);
            }
            Err(e) => {
                if shown {
                    self.unheard = Some(format!("{e:#}"));
                }
                wait = RETRY;
            }
        }
        self.next_look = Some(Instant::now() + wait);
    }

    fn done(&mut self, done: Done) {
        let message = match done {
            Done::Started(Ok(job)) => {
                let id = job.id.clone();
                self.replace(job);
                self.command.clear();
                // Not if the user has moved on.
                if self.page == Page::New {
                    self.go(Page::Job(id));
                }
                return;
            }
            Done::Stopped(Ok(job)) => {
                let text = format!("{} {}.", job.id, describe(&job).0.to_lowercase());
                self.replace(job);
                // The rest of its output.
                self.log = None;
                self.next_look = None;
                Ok(text)
            }
            Done::Pulled(folder, Ok(report)) if report.failed.is_empty() => {
                self.results = Some(folder.clone());
                Ok(format!("{}, in {}", report.summary, folder.display()))
            }
            Done::Pulled(_, Ok(report)) => Err(report.summary),
            Done::Started(Err(e)) => {
                // A start without an answer can be in the list all the same.
                self.reload();
                Err(format!("{e:#}"))
            }
            Done::Stopped(Err(e)) | Done::Pulled(_, Err(e)) => Err(format!("{e:#}")),
        };
        self.message = Some(message);
    }

    fn replace(&mut self, job: Job) {
        match self.list.iter_mut().find(|known| known.id == job.id) {
            Some(known) => *known = job,
            None => self.list.insert(0, job),
        }
    }

    /// The job to ask about next: the one shown, or else one that hasn't
    /// ended, taking turns.
    fn wanted(&self) -> Option<(String, bool)> {
        match &self.page {
            Page::Job(id) => {
                let job = self.list.iter().find(|job| job.id == *id)?;
                let known = self
                    .log
                    .as_ref()
                    .is_some_and(|log| log.id == *id && log.whole);
                (!known || unfinished(job)).then(|| (id.clone(), true))
            }
            _ => {
                let open: Vec<_> = self.list.iter().filter(|job| unfinished(job)).collect();
                let turn = now() as usize / POLL.as_secs() as usize;
                let job = open.get(turn % open.len().max(1))?;
                Some((job.id.clone(), false))
            }
        }
    }

    /// Asks about a job when it's time.
    fn keep_up(&mut self, rt: &tokio::runtime::Handle, ctx: &egui::Context) {
        let due = self.next_look.is_none_or(|at| Instant::now() >= at);
        if let Some((id, log)) = self.wanted() {
            // Whatever else is being done to a job changes it.
            if due && !self.look.is_running() && !self.act.is_running() {
                self.looking.clone_from(&id);
                self.look = BgTask::spawn(rt, ctx, async move {
                    let job = jobs::status(&id, false).await;
                    // After the status, so that the log of a job that has
                    // ended is all there.
                    let log = match (&job, log) {
                        (Ok(_), true) => Some(
                            jobs::logs(&id, Some(LINES), false, false)
                                .await
                                .map(|output| output.stdout),
                        ),
                        _ => None,
                    };
                    Look { id, job, log }
                });
            }
            ctx.request_repaint_after(Duration::from_secs(1));
        }
    }

    fn list_page(&mut self, ui: &mut Ui, env: &Env, height: f32) {
        ui.horizontal(|ui| {
            let new = Button::new("New job…").kind(Kind::Primary);
            if ui
                .add_enabled(!env.targets.is_empty(), new)
                .on_disabled_hover_text("None of your other computers is online")
                .clicked()
            {
                self.go(Page::New);
            }
            help(ui, "Commands that keep running after you disconnect.");
        });
        self.message_line(ui);
        ui.add_space(4.0);
        if self.list.is_empty() {
            help(
                ui,
                "No jobs yet. Jobs that coding agents or `cl job` start from this computer show \
                 up here too.",
            );
            return;
        }
        let now = now();
        let mut open = None;
        widgets::inset_surface().show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            egui::ScrollArea::vertical()
                .id_salt("jobs_list")
                .max_height(height - 50.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    for (i, job) in self.list.iter().enumerate() {
                        if i > 0 {
                            widgets::rule(ui);
                        }
                        if job_row(ui, job, now) {
                            open = Some(job.id.clone());
                        }
                    }
                });
        });
        if let Some(id) = open {
            self.go(Page::Job(id));
        }
    }

    fn new_page(&mut self, ui: &mut Ui, rt: &tokio::runtime::Handle, env: &Env, height: f32) {
        if !env.targets.iter().any(|t| t.name == self.device)
            && let Some(first) = env.targets.first()
        {
            self.device.clone_from(&first.name);
        }
        let windows = env
            .targets
            .iter()
            .any(|t| t.name == self.device && t.windows);
        let starting = self.act.is_running();
        ui.add_enabled_ui(!starting, |ui| {
            let label = ui.label(RichText::new("Computer").color(theme::MUTED));
            egui::ComboBox::from_id_salt("job_device")
                .selected_text(self.device.as_str())
                .width(ui.available_width())
                .show_ui(ui, |ui| {
                    for target in env.targets {
                        ui.selectable_value(
                            &mut self.device,
                            target.name.clone(),
                            target.name.as_str(),
                        );
                    }
                })
                .response
                .labelled_by(label.id);

            let shell = if windows {
                "Command, for PowerShell"
            } else {
                "Command"
            };
            let label = ui.label(RichText::new(shell).color(theme::MUTED));
            egui::ScrollArea::vertical()
                .id_salt("job_command")
                .max_height((height - 150.0).clamp(60.0, 180.0))
                .show(ui, |ui| {
                    let edit = ui
                        .add(
                            egui::TextEdit::multiline(&mut self.command)
                                .font(theme::mono(12.5))
                                .margin(Margin::symmetric(8, 6))
                                .desired_rows(4)
                                .desired_width(f32::INFINITY),
                        )
                        .labelled_by(label.id);
                    if std::mem::take(&mut self.focus) {
                        edit.request_focus();
                    }
                });

            let label = ui.label(RichText::new("Folder to run in").color(theme::MUTED));
            ui.add(
                egui::TextEdit::singleline(&mut self.folder)
                    .hint_text("The home folder")
                    .font(theme::mono(12.5))
                    .margin(Margin::symmetric(8, 6))
                    .desired_width(f32::INFINITY),
            )
            .labelled_by(label.id);
        });
        let out = if windows {
            "$env:CL_JOB_OUT"
        } else {
            "$CL_JOB_OUT"
        };
        help(
            ui,
            format!("Files the command leaves in {out} can be copied here afterwards."),
        );
        self.message_line(ui);
        ui.horizontal(|ui| {
            let ready = !starting
                && !self.command.trim().is_empty()
                && env.targets.iter().any(|t| t.name == self.device);
            let start = Button::new("Start").kind(Kind::Primary);
            if ui.add_enabled(ready, start).clicked() {
                let start = jobs::Start {
                    device: self.device.clone(),
                    command: self.command.trim().to_owned(),
                    cwd: some(&self.folder),
                    output: None,
                    user: None,
                    port: None,
                };
                self.message = None;
                self.act = BgTask::spawn(rt, ui.ctx(), async move {
                    Done::Started(start.run(false).await)
                });
            }
            if ui.add(Button::new("Back").kind(Kind::Ghost)).clicked() {
                self.go(Page::List);
            }
            if starting {
                ui.add(egui::Spinner::new().size(14.0));
                help(ui, "Starting…");
            }
        });
    }

    fn job_page(
        &mut self,
        ui: &mut Ui,
        rt: &tokio::runtime::Handle,
        env: &Env,
        job: &Job,
        height: f32,
    ) {
        let (state, color) = describe(job);
        let now = now();
        ui.horizontal(|ui| {
            widgets::dot(ui, color);
            ui.label(RichText::new(format!("{state} on {}", job.device)).color(color));
            let mut when = format!("started {}", ago(job.started_at, now));
            if let Some(ended) = job.ended_at {
                when = format!("{when}, ended {}", ago(ended, now));
            }
            help(ui, when);
        });
        egui::ScrollArea::vertical()
            .id_salt("job_command_shown")
            .max_height(64.0)
            .show(ui, |ui| {
                let command = RichText::new(&job.command).font(theme::mono(12.0));
                ui.add(egui::Label::new(command).wrap().selectable(true));
            });

        let shown = self.log.as_ref().filter(|log| log.id == job.id);
        widgets::inset_surface()
            .inner_margin(Margin::symmetric(8, 6))
            .show(ui, |ui| {
                egui::ScrollArea::both()
                    .id_salt(("job_log", &job.id))
                    .max_height((height - 170.0).clamp(80.0, 320.0))
                    .auto_shrink(false)
                    .stick_to_bottom(true)
                    .show(ui, |ui| match shown {
                        Some(log) if log.text.trim().is_empty() => {
                            help(ui, "It has printed nothing.");
                        }
                        Some(log) => {
                            let text = RichText::new(log.text.trim_end()).font(theme::mono(11.5));
                            ui.add(egui::Label::new(text).extend().selectable(true));
                        }
                        None if self.unheard.is_some() => help(ui, "Its output couldn't be read."),
                        None => {
                            ui.horizontal(|ui| {
                                ui.add(egui::Spinner::new().size(14.0));
                                help(ui, "Reading what it printed…");
                            });
                        }
                    });
            });
        if let Some(why) = &self.unheard {
            let why = format!("No news from {}: {why}", job.device);
            ui.add(egui::Label::new(RichText::new(why).small().color(theme::AMBER)).wrap());
        }
        self.message_line(ui);

        let acting = self.act.is_running();
        if self.confirm_stop && unfinished(job) {
            ui.label("Stop this job and everything it started?");
            ui.horizontal(|ui| {
                let go = Button::new("Stop job").kind(Kind::Danger);
                if ui.add_enabled(!acting, go).clicked() {
                    self.confirm_stop = false;
                    self.message = None;
                    let id = job.id.clone();
                    self.act = BgTask::spawn(rt, ui.ctx(), async move {
                        Done::Stopped(jobs::stop(&id, false).await)
                    });
                }
                if ui.add(Button::new("Cancel").kind(Kind::Ghost)).clicked() {
                    self.confirm_stop = false;
                }
            });
            return;
        }
        ui.horizontal(|ui| {
            if ui.add(Button::new("Back").kind(Kind::Ghost)).clicked() {
                self.go(Page::List);
            }
            let get = Button::new("Get results");
            if ui
                .add_enabled(!acting && job.output.is_some(), get)
                .on_hover_text(
                    "Copy the job's output folder into your received-files folder. Nothing is \
                     deleted.",
                )
                .clicked()
            {
                self.pull(rt, ui.ctx(), env, job);
            }
            if let Some(folder) = &self.results
                && ui.add(Button::new("Open folder")).clicked()
                && let Err(e) = super::open_in_file_manager(folder)
            {
                self.message = Some(Err(format!("{e:#}")));
            }
            if unfinished(job) {
                let stop = Button::new("Stop…").kind(Kind::Danger);
                if ui.add_enabled(!acting, stop).clicked() {
                    self.confirm_stop = true;
                }
            }
            // A look in progress would save the job again.
            let free = !acting && self.looking != job.id;
            // One whose start got no answer may never have been there.
            if job.state != State::Running
                && ui
                    .add_enabled(free, Button::new("Remove from list").kind(Kind::Ghost))
                    .on_hover_text(format!("Its files on {} stay.", job.device))
                    .clicked()
            {
                let removed = jobs::forget(&job.id);
                self.go(Page::List);
                self.reload();
                if let Err(e) = removed {
                    self.message = Some(Err(format!("{e:#}")));
                }
            }
            if acting {
                ui.add(egui::Spinner::new().size(14.0));
            }
        });
    }

    fn pull(&mut self, rt: &tokio::runtime::Handle, ctx: &egui::Context, env: &Env, job: &Job) {
        let folder = match crate::transfer::folder() {
            Ok(folder) => folder.join(&job.id),
            Err(e) => {
                self.message = Some(Err(format!("{e:#}")));
                return;
            }
        };
        let pull = jobs::Pull {
            id: job.id.clone(),
            to: Some(folder.clone()),
            delete: false,
            dry_run: false,
            via: (env.route)(&job.device),
            port: env.port,
        };
        self.message = None;
        self.results = None;
        self.act = BgTask::spawn(rt, ctx, async move {
            Done::Pulled(folder, pull.run(false).await)
        });
    }

    fn message_line(&self, ui: &mut Ui) {
        let (text, color) = match &self.message {
            Some(Ok(text)) => (text, theme::GREEN),
            Some(Err(text)) => (text, theme::RED),
            None => return,
        };
        ui.add(egui::Label::new(RichText::new(text).color(color)).wrap());
    }
}

fn some(text: &str) -> Option<String> {
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

fn unfinished(job: &Job) -> bool {
    matches!(job.state, State::Starting | State::Running)
}

/// A job's state in words, and its colour.
fn describe(job: &Job) -> (String, Color32) {
    match (job.state, job.exit_code) {
        (State::Starting, _) => ("Not heard from yet".into(), theme::AMBER),
        (State::Running, _) => ("Running".into(), theme::ACCENT),
        (State::Finished, Some(0)) => ("Finished".into(), theme::GREEN),
        (State::Finished, Some(code)) => (format!("Failed with exit code {code}"), theme::RED),
        (State::Finished, None) => ("Finished".into(), theme::MUTED),
        (State::Stopped, _) => ("Stopped".into(), theme::MUTED),
        (State::Lost, _) => (
            "Lost: its computer restarted or ended it".into(),
            theme::AMBER,
        ),
    }
}

fn help(ui: &mut Ui, text: impl Into<String>) {
    let text = RichText::new(text.into()).small().color(theme::MUTED);
    ui.add(egui::Label::new(text).wrap());
}

/// One job in the list. Returns whether it was clicked.
fn job_row(ui: &mut Ui, job: &Job, now: i64) -> bool {
    let (rect, response) = widgets::row(ui, ROW, Sense::click());
    let (state, color) = describe(job);
    let command = job.command.lines().next().unwrap_or_default();
    response.widget_info(|| {
        let label = format!("{command}, {state} on {}", job.device);
        egui::WidgetInfo::labeled(egui::Role::Button, true, label)
    });
    if ui.is_rect_visible(rect) {
        let painter = ui.painter_at(rect);
        if response.hovered() || response.has_focus() {
            painter.rect_filled(rect.shrink(2.0), 6.0, theme::HOVER);
        }
        painter.circle_filled(pos2(rect.left() + 18.0, rect.center().y), 4.0, color);
        let left = rect.left() + 34.0;
        let width = rect.right() - 12.0 - left;
        widgets::text(
            &painter,
            pos2(left, rect.top() + 15.0),
            Align2::LEFT_CENTER,
            command,
            theme::mono(12.5),
            theme::TEXT,
            width,
        );
        let when = job.ended_at.unwrap_or(job.started_at);
        widgets::text(
            &painter,
            pos2(left, rect.top() + 33.0),
            Align2::LEFT_CENTER,
            format!("{} · {state} · {}", job.device, ago(when, now)),
            theme::regular(11.5),
            theme::MUTED,
            width,
        );
    }
    response
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .clicked()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn job(id: &str, state: State) -> Job {
        Job {
            id: id.into(),
            device: "room-pc".into(),
            command: "cargo build --release".into(),
            state,
            started_at: 1000,
            ended_at: None,
            exit_code: None,
            folder: None,
            output: Some("/out".into()),
            log_bytes: None,
            user: None,
            port: None,
        }
    }

    /// Draws the dialog twice, as egui needs, and returns its text.
    fn texts(dialog: &mut Dialog, targets: &[Target]) -> String {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        // Nothing is asked of any computer.
        dialog.open = true;
        let mut drawn = String::new();
        for _ in 0..2 {
            dialog.next_look = Some(Instant::now() + Duration::from_secs(60));
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 600.0),
                )),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                let env = Env {
                    targets,
                    port: 1,
                    route: &|_| Route::Auto,
                };
                dialog.show(rt.handle(), ui.ctx(), &env);
            });
            output.textures_delta.clear();
            drawn = output
                .shapes
                .iter()
                .filter_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) => Some(text.galley.job.text.clone() + "\n"),
                    _ => None,
                })
                .collect();
        }
        drawn
    }

    #[test]
    fn the_list_shows_every_job_and_how_it_went() {
        let mut dialog = Dialog::default();
        assert!(texts(&mut dialog, &[]).contains("No jobs yet"));
        let mut failed = job("a", State::Finished);
        failed.exit_code = Some(7);
        dialog.list = vec![job("b", State::Running), failed];
        let drawn = texts(&mut dialog, &[]);
        assert!(drawn.contains("cargo build --release"), "{drawn}");
        assert!(drawn.contains("room-pc · Running"), "{drawn}");
        assert!(drawn.contains("Failed with exit code 7"), "{drawn}");
    }

    #[test]
    fn a_new_job_goes_to_an_online_computer() {
        let mut dialog = Dialog {
            page: Page::New,
            device: "gone".into(),
            ..Default::default()
        };
        let target = Target {
            name: "room-pc".into(),
            windows: true,
        };
        let drawn = texts(&mut dialog, &[target]);
        assert_eq!(dialog.device, "room-pc");
        assert!(drawn.contains("PowerShell"), "{drawn}");
    }

    #[test]
    fn a_job_offers_what_can_be_done_with_it() {
        let mut dialog = Dialog {
            page: Page::Job("a".into()),
            list: vec![job("a", State::Running)],
            log: Some(Log {
                id: "a".into(),
                text: "Compiling x\n".into(),
                whole: false,
            }),
            ..Default::default()
        };
        let drawn = texts(&mut dialog, &[]);
        assert!(drawn.contains("Compiling x"), "{drawn}");
        assert!(drawn.contains("Stop…") && !drawn.contains("Remove from list"));
        dialog.confirm_stop = true;
        assert!(texts(&mut dialog, &[]).contains("Stop this job"));
        // It can end while being asked.
        dialog.list[0].state = State::Finished;
        let drawn = texts(&mut dialog, &[]);
        assert!(
            drawn.contains("Remove from list") && !drawn.contains("Stop"),
            "{drawn}"
        );
    }

    #[test]
    fn only_jobs_with_news_to_come_are_asked_about() {
        let mut dialog = Dialog {
            list: vec![job("a", State::Finished), job("b", State::Running)],
            ..Default::default()
        };
        assert_eq!(dialog.wanted(), Some(("b".into(), false)));
        dialog.page = Page::Job("a".into());
        assert_eq!(dialog.wanted(), Some(("a".into(), true)), "its log");
        dialog.looked(Look {
            id: "a".into(),
            job: Ok(job("a", State::Finished)),
            log: Some(Ok("done".into())),
        });
        assert_eq!(dialog.wanted(), None);
        // A job that can't be reached keeps what is known of it.
        dialog.page = Page::Job("b".into());
        dialog.looked(Look {
            id: "b".into(),
            job: Err(anyhow::anyhow!("offline")),
            log: None,
        });
        assert_eq!(dialog.unheard.as_deref(), Some("offline"));
        assert_eq!(dialog.list[1].state, State::Running);
    }
}
