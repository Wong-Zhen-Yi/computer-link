//! The Screen card's Render Link view: connects to the standalone Render Link
//! (`rl`) companion app when installed, or offers a one-click install when it
//! isn't. Both apps work completely independently.

use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui::{self, Rect, RichText, Ui};

use super::task::{BgTask, PollState};
use super::widgets::{self, Spinner};
use super::{Gui, theme};
use crate::render_link::{self, ComputerStatus, Installed, LiveJob, StatusSnapshot};

const REFRESH: Duration = Duration::from_secs(5);

#[derive(Default)]
pub(super) struct RenderLinkView {
    /// Whether we have checked at least once for an installed `rl` binary.
    probed: bool,
    installed: Option<Installed>,
    snapshot: Option<StatusSnapshot>,
    error: Option<String>,
    notice: Option<String>,
    last_refresh: Option<Instant>,
    poll_job: BgTask<PollResult>,
    install_job: BgTask<Result<Installed, String>>,
    install_status: Option<Arc<Mutex<String>>>,
    action_job: BgTask<Result<String, String>>,
}

struct PollResult {
    installed: Option<Installed>,
    snapshot: Result<StatusSnapshot, String>,
}

impl RenderLinkView {
    /// Number of currently running/queued Render Link jobs (for the tab badge).
    pub(super) fn live_job_count(&self) -> usize {
        self.snapshot.as_ref().map_or(0, |s| s.live_jobs.len())
    }

    fn poll_tasks(&mut self, ctx: &egui::Context) {
        if let PollState::Ready(res) = self.poll_job.poll_state() {
            self.probed = true;
            self.installed = res.installed;
            match res.snapshot {
                Ok(snap) => {
                    self.snapshot = Some(snap);
                    self.error = None;
                }
                Err(err) => {
                    if self.installed.is_some() {
                        self.error = Some(err);
                    } else {
                        self.snapshot = None;
                        self.error = None;
                    }
                }
            }
            self.last_refresh = Some(Instant::now());
        }

        if let PollState::Ready(res) = self.install_job.poll_state() {
            self.install_status = None;
            match res {
                Ok(inst) => {
                    self.probed = true;
                    self.installed = Some(inst);
                    self.error = None;
                    self.notice = Some("Render Link installed and ready.".into());
                    self.trigger_refresh(ctx);
                }
                Err(err) => {
                    self.error = Some(err);
                }
            }
        }

        if let PollState::Ready(res) = self.action_job.poll_state() {
            match res {
                Ok(msg) => {
                    self.notice = Some(msg);
                    self.error = None;
                    self.trigger_refresh(ctx);
                }
                Err(err) => {
                    self.error = Some(err);
                }
            }
        }
    }

    fn trigger_refresh(&mut self, ctx: &egui::Context) {
        if self.poll_job.is_running() || self.install_job.is_running() {
            return;
        }
        self.poll_job = BgTask::spawn_thread(ctx, || {
            let installed = render_link::detect();
            let snapshot = match &installed {
                Some(inst) => render_link::query_status(&inst.path).map_err(|e| format!("{e:#}")),
                None => Ok(StatusSnapshot::default()),
            };
            PollResult {
                installed,
                snapshot,
            }
        });
    }

    fn start_install(&mut self, ctx: &egui::Context) {
        if self.install_job.is_running() {
            return;
        }
        self.error = None;
        self.notice = None;
        let status = Arc::new(Mutex::new("Preparing Render Link installation…".to_owned()));
        self.install_status = Some(status.clone());
        let ctx_bg = ctx.clone();
        self.install_job = BgTask::spawn_thread(ctx, move || {
            render_link::install(|msg| {
                if let Ok(mut guard) = status.lock() {
                    *guard = msg.to_owned();
                }
                ctx_bg.request_repaint();
            })
            .map_err(|e| format!("{e:#}"))
        });
    }
}

impl Gui {
    pub(super) fn render_link_well(&mut self, ui: &mut Ui, rect: Rect, target: &str, local: bool) {
        let ctx = ui.ctx().clone();
        self.render_link.poll_tasks(&ctx);

        let due = self
            .render_link
            .last_refresh
            .is_none_or(|t| t.elapsed() >= REFRESH);
        if (!self.render_link.probed || due) && !self.render_link.install_job.is_running() {
            self.render_link.trigger_refresh(&ctx);
        }
        if self.render_link.installed.is_some() {
            ctx.request_repaint_after(REFRESH);
        }

        let inner = rect.shrink2(egui::vec2(16.0, 12.0));
        let mut child = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(inner)
                .layout(egui::Layout::top_down(egui::Align::LEFT)),
        );
        egui::ScrollArea::vertical()
            .auto_shrink([false, false])
            .show(&mut child, |ui| {
                if self.render_link.install_job.is_running() {
                    self.render_link_installing_ui(ui);
                    return;
                }
                if !self.render_link.probed && self.render_link.poll_job.is_running() {
                    ui.horizontal(|ui| {
                        ui.add(Spinner::default());
                        ui.label(RichText::new("Checking for Render Link…").color(theme::MUTED));
                    });
                    return;
                }
                let Some(inst) = self.render_link.installed.clone() else {
                    self.render_link_not_installed_ui(ui);
                    return;
                };
                self.render_link_connected_ui(ui, &inst, target, local);
            });
    }

    fn render_link_installing_ui(&mut self, ui: &mut Ui) {
        let msg = self
            .render_link
            .install_status
            .as_ref()
            .and_then(|s| s.lock().ok().map(|g| g.clone()))
            .unwrap_or_else(|| "Installing Render Link…".into());
        ui.add_space(12.0);
        ui.label(RichText::new("Installing Render Link").strong().size(15.0));
        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.add(Spinner::default());
            ui.label(RichText::new(msg).color(theme::MUTED));
        });
        ui.add_space(6.0);
        ui.label(
            RichText::new(
                "You can keep using Computer Link while Render Link finishes installing.",
            )
            .small()
            .color(theme::FAINT),
        );
    }

    fn render_link_not_installed_ui(&mut self, ui: &mut Ui) {
        ui.add_space(8.0);
        ui.label(
            RichText::new("Render Link is not installed")
                .strong()
                .size(15.0),
        );
        ui.add_space(4.0);
        ui.label(
            RichText::new(
                "Render Link is an optional companion app for offloading heavy renders, \
                 builds, and GPU/CPU jobs to your other computers with memory guards and \
                 verified file transfer. Both apps work independently and communicate when \
                 both are installed.",
            )
            .color(theme::MUTED),
        );
        ui.add_space(12.0);
        ui.horizontal(|ui| {
            if ui
                .add(widgets::Button::new("Install Render Link").kind(widgets::Kind::Primary))
                .clicked()
            {
                let ctx = ui.ctx().clone();
                self.render_link.start_install(&ctx);
            }
            if ui.button("Refresh").clicked() {
                let ctx = ui.ctx().clone();
                self.render_link.trigger_refresh(&ctx);
            }
        });
        if let Some(err) = &self.render_link.error {
            ui.add_space(8.0);
            ui.label(RichText::new(err).small().color(theme::RED));
        }
    }

    fn render_link_connected_ui(
        &mut self,
        ui: &mut Ui,
        inst: &Installed,
        target: &str,
        local: bool,
    ) {
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Render Link").strong().size(14.0));
            ui.label(RichText::new(&inst.version).small().color(theme::MUTED));
            ui.add_space(8.0);
            if ui
                .add(widgets::Button::new("Open Render Link").kind(widgets::Kind::Primary))
                .clicked()
                && let Err(e) = render_link::open_gui(&inst.path, None)
            {
                self.render_link.error = Some(format!("{e:#}"));
            }
            if ui.button("New job…").clicked()
                && let Err(e) = render_link::open_gui(&inst.path, Some("New job"))
            {
                self.render_link.error = Some(format!("{e:#}"));
            }
            if ui.button("Refresh").clicked() {
                let ctx = ui.ctx().clone();
                self.render_link.trigger_refresh(&ctx);
            }
            if self.render_link.poll_job.is_running() || self.render_link.action_job.is_running() {
                ui.add(Spinner::default());
            }
        });

        if let Some(note) = &self.render_link.notice {
            ui.add_space(4.0);
            ui.label(RichText::new(note).small().color(theme::GREEN));
        }
        if let Some(err) = &self.render_link.error {
            ui.add_space(4.0);
            ui.label(RichText::new(err).small().color(theme::RED));
        }

        let Some(snap) = self.render_link.snapshot.clone() else {
            return;
        };

        // Highlight the computer matching the currently selected Computer Link device.
        let matched = find_matching_computer(&snap.computers, target, local);
        ui.add_space(10.0);
        if let Some(comp) = matched {
            self.render_link_computer_card(ui, inst, comp);
        } else if !target.is_empty() {
            ui.label(
                RichText::new(format!(
                    "{target} is not configured in Render Link yet. Open Render Link → Computers to add it."
                ))
                .small()
                .color(theme::MUTED),
            );
        }

        ui.add_space(10.0);
        ui.label(
            RichText::new(format!("Active & queued jobs ({})", snap.live_jobs.len()))
                .strong()
                .small()
                .color(theme::MUTED),
        );
        ui.add_space(4.0);
        if snap.live_jobs.is_empty() {
            ui.label(
                RichText::new("No active Render Link jobs.")
                    .small()
                    .color(theme::FAINT),
            );
        } else {
            for job in &snap.live_jobs {
                self.render_link_job_row(ui, inst, job);
            }
        }

        if !snap.computers.is_empty() {
            ui.add_space(10.0);
            ui.label(
                RichText::new(format!(
                    "Render Link computers ({} online, {} unavailable)",
                    snap.computers.len(),
                    snap.unavailable.len()
                ))
                .strong()
                .small()
                .color(theme::MUTED),
            );
            ui.add_space(4.0);
            for comp in &snap.computers {
                let gpu = comp
                    .gpu_name
                    .as_deref()
                    .map(|g| {
                        format!(
                            " · {g} ({}/{} GB VRAM free)",
                            comp.vram_free_mib / 1024,
                            comp.vram_total_mib / 1024
                        )
                    })
                    .unwrap_or_default();
                let label = if comp.name == "local" {
                    format!("{} (this PC)", comp.node)
                } else {
                    comp.name.clone()
                };
                ui.label(
                    RichText::new(format!(
                        "{label}: {} · {}/{} GB RAM free{gpu} · {} running, {} waiting",
                        comp.participation,
                        comp.ram_free_mib / 1024,
                        comp.ram_total_mib / 1024,
                        comp.running,
                        comp.waiting
                    ))
                    .small()
                    .color(theme::MUTED),
                );
            }
        }
    }

    fn render_link_computer_card(&mut self, ui: &mut Ui, inst: &Installed, comp: &ComputerStatus) {
        egui::Frame::new()
            .fill(theme::RAISED)
            .corner_radius(egui::CornerRadius::same(6))
            .inner_margin(egui::Margin::symmetric(10, 8))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    let title = if comp.name == "local" {
                        format!("{} (this PC)", comp.node)
                    } else {
                        comp.name.clone()
                    };
                    ui.label(RichText::new(title).strong());
                    ui.label(
                        RichText::new(format!(
                            "{}/{} GB RAM free",
                            comp.ram_free_mib / 1024,
                            comp.ram_total_mib / 1024
                        ))
                        .small()
                        .color(theme::MUTED),
                    );
                    if let Some(gpu) = &comp.gpu_name {
                        ui.label(
                            RichText::new(format!(
                                "{gpu} · {}/{} GB VRAM free",
                                comp.vram_free_mib / 1024,
                                comp.vram_total_mib / 1024
                            ))
                            .small()
                            .color(theme::MUTED),
                        );
                    }
                });
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Takes jobs:").small().color(theme::MUTED));
                    for (mode, label) in [("on", "All"), ("simple", "Light only"), ("off", "Off")] {
                        let selected = matches!(
                            (comp.participation.as_str(), mode),
                            ("all" | "on", "on") | ("simple", "simple") | ("off", "off")
                        );
                        if ui.selectable_label(selected, label).clicked() && !selected {
                            let bin = inst.path.clone();
                            let device = (comp.name != "local").then(|| comp.name.clone());
                            let target_label = comp.name.clone();
                            let mode_owned = mode.to_owned();
                            let ctx = ui.ctx().clone();
                            self.render_link.action_job = BgTask::spawn_thread(&ctx, move || {
                                render_link::set_participation(&bin, device.as_deref(), &mode_owned)
                                    .map(|()| format!("{target_label}: takes jobs → {label}"))
                                    .map_err(|e| format!("{e:#}"))
                            });
                        }
                    }
                });
            });
    }

    fn render_link_job_row(&mut self, ui: &mut Ui, inst: &Installed, job: &LiveJob) {
        ui.horizontal(|ui| {
            ui.label(RichText::new(&job.name).strong().small());
            ui.label(
                RichText::new(format!(
                    "[{} · {} · {}s]",
                    job.status, job.target, job.elapsed_s as u64
                ))
                .small()
                .color(theme::MUTED),
            );
            if !job.note.is_empty() {
                ui.label(RichText::new(&job.note).small().color(theme::FAINT));
            }
            if ui.small_button("Cancel").clicked() {
                let bin = inst.path.clone();
                let run_id = job.run_id.clone();
                let name = job.name.clone();
                let ctx = ui.ctx().clone();
                self.render_link.action_job = BgTask::spawn_thread(&ctx, move || {
                    render_link::cancel_job(&bin, &run_id)
                        .map(|()| format!("Cancelled {name}"))
                        .map_err(|e| format!("{e:#}"))
                });
            }
        });
    }
}

fn find_matching_computer<'a>(
    computers: &'a [ComputerStatus],
    target: &str,
    local: bool,
) -> Option<&'a ComputerStatus> {
    if local {
        return computers.iter().find(|c| c.name == "local");
    }
    let short = target.split('.').next().unwrap_or(target);
    computers.iter().find(|c| {
        c.name.eq_ignore_ascii_case(target)
            || c.name.eq_ignore_ascii_case(short)
            || c.node.eq_ignore_ascii_case(target)
            || c.node.eq_ignore_ascii_case(short)
    })
}
