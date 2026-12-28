//! The Screen card's Agents view: the coding agents using `cl mcp` on the
//! selected computer and the tool calls that involve it, both the ones its
//! own agents made (outgoing) and the ones agents on other computers made to
//! it (incoming).
//!
//! Each computer only logs what its own agents ask for, so the launcher asks
//! this computer and every hosting computer for their logs
//! (`Request::AgentActivity`) while the view is open, and picks out the calls
//! that come from or go to the selected one.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use eframe::egui::{
    self, Align2, CornerRadius, CursorIcon, Rect, RichText, Sense, Stroke, StrokeKind, Ui, vec2,
};

use super::task::{BgTask, PollState};
use super::widgets::{self, Spinner};
use super::{AppState, Gui, THIS_COMPUTER, theme};
use crate::agents::{Agent, Status};
use crate::proto::{AgentActivity, AgentCall, AgentOutcome, Reply, Request};

/// Why a host that doesn't answer is probably not listing its agents.
const OLD_HOST: &str = "no answer. Update Computer Link there if it is older than this one";
/// How often the logs are asked for again while the view is open.
const REFRESH: Duration = Duration::from_secs(4);
/// How long one computer has to answer.
const ASK_TIMEOUT: Duration = Duration::from_secs(6);
/// How often the registrations with Claude Code and Codex are read again.
const REGISTRATIONS_EVERY: Duration = Duration::from_secs(30);
const ROW: f32 = 28.0;
/// The most calls listed.
const MAX_ROWS: usize = 150;

#[derive(Clone, Copy, PartialEq, Eq, Default, Debug)]
enum Filter {
    #[default]
    All,
    Incoming,
    Outgoing,
    Failed,
}

/// What one computer's log said, or why it couldn't be read.
type Answer = Result<AgentActivity, String>;
type GuardAnswer = Option<crate::pool::guard::GuardSnapshot>;

#[derive(Default)]
pub(super) struct AgentsView {
    /// The latest answer from each computer, by lowercase name.
    computers: HashMap<String, Answer>,
    /// The latest load-guard snapshot from each computer, by lowercase name.
    guards: HashMap<String, crate::pool::guard::GuardSnapshot>,
    job: BgTask<Vec<(String, Answer, GuardAnswer)>>,
    asked: Option<Instant>,
    /// When the last answers arrived.
    heard: Option<Instant>,
    registrations: Option<(Instant, Vec<(&'static str, Registration)>)>,
    registrations_job: BgTask<Vec<(&'static str, Registration)>>,
    filter: Filter,
    /// Expanded rows, by computer, time and tool.
    open: HashSet<(String, u64, String)>,
}

/// How an agent stands with Computer Link's MCP server on this computer.
#[derive(Clone, Debug, PartialEq)]
enum Registration {
    Ready,
    Missing,
    NotInstalled,
    Problem(String),
}

/// One call in the list, with the computer whose agent made it.
struct Entry<'a> {
    from: &'a str,
    call: &'a AgentCall,
    direction: Direction,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Direction {
    /// An agent on another computer acted on the selected one.
    Incoming,
    /// An agent on the selected computer acted on another one, or on none.
    Outgoing,
    /// An agent on the selected computer acted on that same computer.
    Itself,
}

impl Gui {
    /// Lowercase names the selected computer may go by in a call's `device`
    /// argument: its Tailscale names and addresses.
    fn agent_aliases(&self, target: &str, local: bool) -> Vec<String> {
        let tailnet = self.tailnet.lock().unwrap();
        let node = if local {
            tailnet.me.as_ref()
        } else {
            tailnet
                .devices
                .iter()
                .map(|device| &device.node)
                .find(|node| node.matches_name(target))
        };
        let mut aliases = vec![target.to_ascii_lowercase()];
        if let Some(node) = node {
            aliases.push(node.short_name().to_ascii_lowercase());
            aliases.push(node.dns().to_ascii_lowercase());
            aliases.push(node.host_name.to_ascii_lowercase());
            aliases.extend(node.tailscale_ips.iter().map(ToString::to_string));
        }
        if local {
            aliases.push(THIS_COMPUTER.to_owned());
        }
        aliases.retain(|alias| !alias.is_empty());
        aliases
    }

    /// Asks this computer and every hosting computer for their logs, when
    /// it is time to.
    fn refresh_agents(&mut self, ctx: &egui::Context) {
        match self.agents.job.poll_state() {
            PollState::Ready(answers) => {
                self.agents.computers.clear();
                self.agents.guards.clear();
                for (name, answer, guard_snap) in answers {
                    self.agents.computers.insert(name.clone(), answer);
                    if let Some(snap) = guard_snap {
                        self.agents.guards.insert(name, snap);
                    }
                }
                self.agents.heard = Some(Instant::now());
            }
            PollState::Closed | PollState::Pending => {}
        }
        if let PollState::Ready(list) = self.agents.registrations_job.poll_state() {
            self.agents.registrations = Some((Instant::now(), list));
        }
        let due = self
            .agents
            .registrations
            .as_ref()
            .is_none_or(|(at, _)| at.elapsed() >= REGISTRATIONS_EVERY);
        if due && !self.agents.registrations_job.is_running() {
            self.agents.registrations_job = BgTask::spawn_thread(ctx, registrations);
        }

        let inactive = ctx
            .input(|i| i.viewport().minimized == Some(true) || i.viewport().focused == Some(false));
        if inactive
            || self.agents.job.is_running()
            || self.agents.asked.is_some_and(|at| at.elapsed() < REFRESH)
        {
            return;
        }
        self.agents.asked = Some(Instant::now());
        let me = self.local_device_name().to_ascii_lowercase();
        let peers: Vec<String> = {
            let tailnet = self.tailnet.lock().unwrap();
            let my_id = tailnet.me.as_ref().map(|node| node.id.clone());
            tailnet
                .devices
                .iter()
                .filter(|device| {
                    matches!(device.app, AppState::Ready | AppState::Busy)
                        && my_id.as_ref() != Some(&device.node.id)
                        && !device.node.short_name().eq_ignore_ascii_case(&me)
                })
                .map(|device| device.node.short_name().to_ascii_lowercase())
                .collect()
        };
        let port = self.remote_port;
        self.agents.job = BgTask::spawn(self.rt.handle(), ctx, async move {
            let mut asks = tokio::task::JoinSet::new();
            asks.spawn(async move {
                let (answer, guard_snap) = tokio::task::spawn_blocking(|| {
                    (
                        Ok(crate::mcp::activity()),
                        Some(crate::pool::guard::local_snapshot()),
                    )
                })
                .await
                .unwrap_or_else(|e| (Err(e.to_string()), None));
                (me, answer, guard_snap)
            });
            for name in peers {
                asks.spawn(async move {
                    let (answer, guard_snap) = tokio::join!(
                        async {
                            tokio::time::timeout(ASK_TIMEOUT, ask(&name, port))
                                .await
                                .unwrap_or_else(|_| Err("did not answer".into()))
                        },
                        async {
                            tokio::time::timeout(
                                ASK_TIMEOUT,
                                crate::pool::guard::fetch_remote_snapshot(&name, port),
                            )
                            .await
                            .ok()
                            .and_then(Result::ok)
                        }
                    );
                    (name, answer, guard_snap)
                });
            }
            asks.join_all().await
        });
    }

    /// The Agents view, filling `rect` inside the Screen card.
    pub(super) fn agents_well(&mut self, ui: &mut Ui, rect: Rect, target: &str, local: bool) {
        let ctx = ui.ctx().clone();
        self.refresh_agents(&ctx);
        // Only tick age labels at 1 Hz while the window is focused.
        if ctx
            .input(|i| i.viewport().minimized != Some(true) && i.viewport().focused != Some(false))
        {
            ctx.request_repaint_after(Duration::from_secs(1));
        }

        let key = if local {
            self.local_device_name().to_ascii_lowercase()
        } else {
            target.to_ascii_lowercase()
        };
        let aliases = self.agent_aliases(target, local);
        let inner = rect.shrink2(vec2(14.0, 8.0));
        let mut ui = ui.new_child(
            egui::UiBuilder::new()
                .max_rect(inner)
                .layout(egui::Layout::top_down(egui::Align::Min)),
        );
        ui.set_clip_rect(inner.intersect(ui.clip_rect()));
        let ui = &mut ui;

        self.agent_sessions(ui, &key, target, local);
        self.pool_guard_strip(ui);
        ui.add_space(6.0);

        let view = &mut self.agents;
        let mut entries = entries(&view.computers, &key, &aliases);
        let counts = [
            entries.len(),
            count(&entries, |e| e.direction == Direction::Incoming),
            count(&entries, |e| e.direction != Direction::Incoming),
            count(&entries, |e| {
                matches!(e.call.outcome, AgentOutcome::Failed { .. })
            }),
        ];
        let labels = [
            format!("All {}", counts[0]),
            format!("Incoming {}", counts[1]),
            format!("Outgoing {}", counts[2]),
            format!("Failed {}", counts[3]),
        ];
        let filter_row_wide = ui.available_width() >= 450.0;
        let show_updated = |ui: &mut Ui| {
            if view.job.is_running() && view.heard.is_none() {
                ui.add(Spinner::default());
            } else if let Some(heard) = view.heard {
                ui.label(
                    RichText::new(format!("Updated {}", ago(heard.elapsed())))
                        .small()
                        .color(theme::FAINT),
                );
            }
        };
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(8.0, 4.0);
            widgets::segmented(
                ui,
                &mut view.filter,
                "Agent calls",
                &[
                    (
                        Filter::All,
                        &labels[0],
                        "Every call from or to this computer",
                    ),
                    (
                        Filter::Incoming,
                        &labels[1],
                        "Calls agents on other computers made to this one",
                    ),
                    (
                        Filter::Outgoing,
                        &labels[2],
                        "Calls this computer's agents made",
                    ),
                    (Filter::Failed, &labels[3], "Calls that failed"),
                ],
            );
            if filter_row_wide {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    show_updated(ui);
                });
            } else {
                show_updated(ui);
            }
        });
        ui.add_space(4.0);
        entries.retain(|entry| match view.filter {
            Filter::All => true,
            Filter::Incoming => entry.direction == Direction::Incoming,
            Filter::Outgoing => entry.direction != Direction::Incoming,
            Filter::Failed => matches!(entry.call.outcome, AgentOutcome::Failed { .. }),
        });
        entries.truncate(MAX_ROWS);

        let unreachable: Vec<&str> = view
            .computers
            .iter()
            // The selected computer's own problem is shown at the top.
            .filter(|(name, answer)| answer.is_err() && name.as_str() != key)
            .map(|(name, _)| name.as_str())
            .collect();
        let footer = if unreachable.is_empty() { 0.0 } else { 20.0 };
        let list_height = (ui.available_height() - footer).max(0.0);
        egui::ScrollArea::vertical()
            .id_salt("agent-calls")
            .max_height(list_height)
            .min_scrolled_height(list_height)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if entries.is_empty() {
                    let text = if view.heard.is_none() {
                        "Reading the agent logs…"
                    } else {
                        "No agent calls involve this computer yet."
                    };
                    ui.add_space(16.0);
                    ui.vertical_centered(|ui| {
                        ui.label(RichText::new(text).color(theme::FAINT));
                    });
                    return;
                }
                let now = now_ms();
                for entry in &entries {
                    let id = (
                        entry.from.to_owned(),
                        entry.call.at_ms,
                        entry.call.tool.clone(),
                    );
                    let open = view.open.contains(&id);
                    if call_row(ui, entry, now, open) {
                        if open {
                            view.open.remove(&id);
                        } else {
                            view.open.insert(id);
                        }
                    }
                    if open {
                        call_detail(ui, entry);
                    }
                }
            });
        if !unreachable.is_empty() {
            let mut names = unreachable;
            names.sort_unstable();
            let text = format!("Couldn't read the log on {}", names.join(", "));
            let hover: Vec<String> = view
                .computers
                .iter()
                .filter(|(name, _)| name.as_str() != key)
                .filter_map(|(name, answer)| answer.as_ref().err().map(|e| format!("{name}: {e}")))
                .collect();
            ui.add(egui::Label::new(RichText::new(text).small().color(theme::AMBER)).truncate())
                .on_hover_text(hover.join("\n"));
        }
    }

    /// Compact two-PC compute pool & load-guard overview inside the Agents view.
    fn pool_guard_strip(&self, ui: &mut Ui) {
        if self.agents.guards.is_empty() {
            return;
        }
        let mut nodes: Vec<(&String, &crate::pool::guard::GuardSnapshot)> =
            self.agents.guards.iter().collect();
        nodes.sort_by(|a, b| a.0.cmp(b.0));

        ui.add_space(4.0);
        egui::Frame::NONE
            .fill(theme::RAISED)
            .stroke(Stroke::new(1.0, theme::LINE))
            .corner_radius(CornerRadius::same(6))
            .inner_margin(egui::Margin::symmetric(8, 6))
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = vec2(8.0, 4.0);
                    ui.label(RichText::new("Load guard").small().color(theme::FAINT));
                    for (name, snap) in &nodes {
                        let (fg, bg) = match snap.state {
                            crate::pool::guard::GuardState::Ok => (theme::GREEN, theme::GREEN_SOFT),
                            crate::pool::guard::GuardState::Warning => {
                                (theme::AMBER, theme::AMBER_SOFT)
                            }
                            crate::pool::guard::GuardState::Holding
                            | crate::pool::guard::GuardState::Acting => {
                                (theme::RED, theme::RED_SOFT)
                            }
                        };
                        let ram = match (snap.effective_ram_free_mib, snap.ram_free_mib) {
                            (Some(eff), Some(raw)) if eff != raw => {
                                format!(
                                    "{:.1}G eff ({:.1}G free)",
                                    eff as f64 / 1024.0,
                                    raw as f64 / 1024.0
                                )
                            }
                            (_, Some(raw)) => format!("{:.1}G free", raw as f64 / 1024.0),
                            _ => "RAM ?".to_owned(),
                        };
                        let mut label = format!(
                            "{name}: {} · {ram}",
                            if snap.pool_enabled == Some(false) {
                                "POOL OFF".to_owned()
                            } else {
                                snap.state.as_str().to_uppercase()
                            }
                        );
                        if !snap.running.is_empty() || !snap.waiting.is_empty() {
                            label.push_str(&format!(
                                " · {} run / {} wait",
                                snap.running.len(),
                                snap.waiting.len()
                            ));
                        }
                        let mut hover = format!(
                            "{name} ({}) — warn < {} MiB, act < {} MiB\nReserved RAM: {} MiB",
                            snap.os,
                            snap.policy.warn_mib,
                            snap.policy.act_mib,
                            snap.reserved_ram_mib
                        );
                        if !snap.running.is_empty() {
                            hover.push_str("\nRunning:");
                            for j in &snap.running {
                                hover.push_str(&format!(
                                    "\n  {} (owner={}, prio={}, {}, {} MiB)",
                                    j.job, j.owner, j.priority, j.status, j.rss_mib
                                ));
                            }
                        }
                        if !snap.waiting.is_empty() {
                            hover.push_str("\nWaiting:");
                            for w in &snap.waiting {
                                hover.push_str(&format!(
                                    "\n  {} (owner={}, {} MiB — {})",
                                    w.job, w.owner, w.reserved_ram_mib, w.reason
                                ));
                            }
                        }
                        if !snap.external_heavy.is_empty() {
                            hover.push_str("\nExternal heavy (report-only):");
                            for e in &snap.external_heavy {
                                hover.push_str(&format!(
                                    "\n  {}×{} {} MiB{}",
                                    e.process_count,
                                    e.group,
                                    e.rss_mib,
                                    if e.outside_lock {
                                        " [outside lock]"
                                    } else {
                                        ""
                                    }
                                ));
                            }
                        }
                        if let Some(last) = &snap.last_action {
                            hover.push_str(&format!("\nLast action: {last}"));
                        }
                        widgets::pill(ui, &label, fg, bg).on_hover_text(hover);
                    }
                });
                if let Some((_, snap)) = nodes
                    .iter()
                    .filter(|(_, s)| s.last_action.is_some())
                    .max_by_key(|(_, s)| s.last_action_ms.unwrap_or(0))
                    && let Some(action) = &snap.last_action
                {
                    ui.add_space(2.0);
                    ui.add(
                        egui::Label::new(
                            RichText::new(format!("Last guard action: {action}"))
                                .small()
                                .color(theme::MUTED),
                        )
                        .truncate(),
                    );
                }
            });
    }

    /// The agents running on the selected computer and, on this computer,
    /// whether Claude Code and Codex are set up to use Computer Link.
    fn agent_sessions(&mut self, ui: &mut Ui, key: &str, target: &str, local: bool) {
        let view = &self.agents;
        let answer = view.computers.get(key);
        ui.horizontal_wrapped(|ui| match answer {
            Some(Ok(activity)) if !activity.sessions.is_empty() => {
                ui.label(
                    RichText::new(format!("Connected on {target}"))
                        .small()
                        .color(theme::FAINT),
                );
                for session in &activity.sessions {
                    let running = activity.calls.iter().find(|call| {
                        call.outcome == AgentOutcome::Running && call.client == session.client
                    });
                    let mut text = agent_name(&session.client).to_owned();
                    if let Some(call) = running {
                        text += &format!(" · {}", call.tool);
                    }
                    let (color, fill) = if running.is_some() {
                        (theme::ACCENT, theme::ACCENT_SOFT)
                    } else {
                        (theme::GREEN, theme::GREEN_SOFT)
                    };
                    let started = now_ms().saturating_sub(session.started_ms);
                    widgets::pill(ui, &text, color, fill).on_hover_text(format!(
                        "{} · process {} · connected {} ago",
                        session.client,
                        session.pid,
                        age_text(Duration::from_millis(started))
                    ));
                }
            }
            Some(Ok(_)) => {
                ui.label(
                    RichText::new(format!("No agent is using Computer Link on {target}"))
                        .color(theme::MUTED),
                );
            }
            Some(Err(e)) => {
                ui.label(RichText::new(format!("Couldn't ask {target}: {e}")).color(theme::AMBER));
            }
            None if self.agents.heard.is_some() => {
                ui.label(
                    RichText::new(format!(
                        "{target} isn't hosting, so its own agents can't be listed"
                    ))
                    .color(theme::MUTED),
                );
            }
            None => {
                ui.label(RichText::new("Asking…").color(theme::MUTED));
            }
        });
        if !local {
            return;
        }
        let Some((_, registrations)) = &view.registrations else {
            return;
        };
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Set up").small().color(theme::FAINT));
            let mut problem = false;
            for (name, registration) in registrations {
                let (text, color, fill, hint) = match registration {
                    Registration::Ready => (
                        format!("{name} ready"),
                        theme::GREEN,
                        theme::GREEN_SOFT,
                        "Can use Computer Link's tools".to_owned(),
                    ),
                    Registration::Missing => (
                        format!("{name} not set up"),
                        theme::AMBER,
                        theme::AMBER_SOFT,
                        "Computer Link's MCP server isn't registered".to_owned(),
                    ),
                    Registration::NotInstalled => (
                        format!("{name} not installed"),
                        theme::MUTED,
                        theme::RAISED,
                        "Not installed on this computer".to_owned(),
                    ),
                    Registration::Problem(why) => (
                        format!("{name} needs attention"),
                        theme::AMBER,
                        theme::AMBER_SOFT,
                        why.clone(),
                    ),
                };
                problem |= matches!(
                    registration,
                    Registration::Missing | Registration::Problem(_)
                );
                widgets::pill(ui, &text, color, fill).on_hover_text(hint);
            }
            if problem {
                ui.label(
                    RichText::new(format!("Run `{} config` to fix", crate::COMMAND))
                        .small()
                        .color(theme::MUTED),
                );
            }
        });
    }
}

/// Asks `device` for its agent log.
async fn ask(device: &str, port: u16) -> Answer {
    let (addr, _) = crate::client::resolve(device, port)
        .await
        .map_err(|e| format!("{e:#}"))?;
    match crate::peer::call_tailscale(addr, Request::AgentActivity, ASK_TIMEOUT, b"agents done")
        .await
    {
        Ok(Some(Reply::AgentActivity(activity))) => Ok(activity),
        Ok(Some(Reply::Refused(why))) => Err(why),
        // Hosts from before `AgentActivity` close the connection instead.
        Ok(_) => Err(OLD_HOST.into()),
        Err(e) => {
            log::debug!("asking {device} for agent activity: {e:#}");
            Err(OLD_HOST.into())
        }
    }
}

/// Reads how Claude Code and Codex are set up. Runs on its own thread: it
/// looks for their programs and reads their settings.
fn registrations() -> Vec<(&'static str, Registration)> {
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    let exe = crate::hosting::binary_path();
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    let exe = std::env::current_exe().map_err(anyhow::Error::from);
    Agent::ALL
        .iter()
        .map(|agent| {
            let registration = match exe.as_ref().map(|exe| agent.status(exe)) {
                Ok(Ok(Status::Registered)) => Registration::Ready,
                Ok(Ok(Status::Unregistered)) => Registration::Missing,
                Ok(Ok(Status::NotInstalled)) => Registration::NotInstalled,
                Ok(Ok(Status::Outdated(old))) => {
                    Registration::Problem(format!("Computer Link's MCP server runs {old}"))
                }
                Ok(Ok(Status::Taken(command))) => Registration::Problem(format!(
                    "Another MCP server named `{}` runs {command}",
                    crate::mcp::NAME
                )),
                Ok(Err(e)) => Registration::Problem(format!("{e:#}")),
                Err(e) => Registration::Problem(format!("{e:#}")),
            };
            (agent.name(), registration)
        })
        .collect()
}

/// The calls that involve the computer called `key` (also known by
/// `aliases`), newest first.
fn entries<'a>(
    computers: &'a HashMap<String, Answer>,
    key: &str,
    aliases: &[String],
) -> Vec<Entry<'a>> {
    let targets_it = |device: &str| {
        let device = device.trim_end_matches('.').to_ascii_lowercase();
        aliases.contains(&device)
    };
    let mut list: Vec<Entry> = computers
        .iter()
        .filter_map(|(from, answer)| Some((from, answer.as_ref().ok()?)))
        .flat_map(|(from, activity)| {
            activity.calls.iter().filter_map(move |call| {
                let mine = from == key;
                let direction = match (mine, targets_it(&call.device)) {
                    (true, true) => Direction::Itself,
                    (true, false) => Direction::Outgoing,
                    (false, true) => Direction::Incoming,
                    (false, false) => return None,
                };
                Some(Entry {
                    from,
                    call,
                    direction,
                })
            })
        })
        .collect();
    list.sort_by_key(|entry| std::cmp::Reverse(entry.call.at_ms));
    list
}

fn count(entries: &[Entry], keep: impl Fn(&Entry) -> bool) -> usize {
    entries.iter().filter(|entry| keep(entry)).count()
}

/// One call. Returns whether it was clicked.
fn call_row(ui: &mut Ui, entry: &Entry, now: u64, open: bool) -> bool {
    let (rect, response) = widgets::row(ui, ROW, Sense::click());
    let response = response.on_hover_cursor(CursorIcon::PointingHand);
    let call = entry.call;
    let painter = ui.painter_at(rect);
    if open {
        painter.rect_filled(rect, CornerRadius::same(4), theme::RAISED);
    } else if response.hovered() {
        painter.rect_filled(rect, CornerRadius::same(4), theme::HOVER);
    }
    if response.has_focus() {
        painter.rect_stroke(
            rect,
            CornerRadius::same(4),
            Stroke::new(2.0, theme::ACCENT),
            StrokeKind::Inside,
        );
    }
    let y = rect.center().y;
    let small = theme::regular(12.0);
    let compact = rect.width() < 400.0;
    let age_w = if compact { 44.0 } else { 58.0 };
    let took_w = if compact { 52.0 } else { 70.0 };
    let tool_w = 112.0_f32.min((rect.width() * 0.28).max(60.0));
    let mut x = rect.left() + 6.0;

    let age = Duration::from_millis(now.saturating_sub(call.at_ms));
    widgets::text(
        &painter,
        egui::pos2(x, y),
        Align2::LEFT_CENTER,
        age_text(age),
        small.clone(),
        theme::FAINT,
        age_w,
    );
    x += age_w + 4.0;

    let status = egui::pos2(x + 7.0, y);
    match &call.outcome {
        AgentOutcome::Running => {
            let mut child = ui.new_child(
                egui::UiBuilder::new().max_rect(Rect::from_center_size(status, vec2(14.0, 14.0))),
            );
            child.add(Spinner::default().color(theme::ACCENT));
        }
        AgentOutcome::Done { .. } => {
            // The UI font has no ✓ on Windows; paint the vector check icon instead.
            widgets::paint_icon(
                &painter,
                Rect::from_center_size(status, vec2(12.0, 12.0)),
                widgets::Icon::Check,
                theme::GREEN,
            );
        }
        AgentOutcome::Failed { .. } => {
            // The UI font has no ✕.
            let stroke = Stroke::new(1.6, theme::RED);
            let d = vec2(3.5, 3.5);
            painter.line_segment([status - d, status + d], stroke);
            painter.line_segment([status + vec2(-d.x, d.y), status + vec2(d.x, -d.y)], stroke);
        }
        AgentOutcome::NoAnswer => {
            painter.text(
                status,
                Align2::CENTER_CENTER,
                "–",
                small.clone(),
                theme::FAINT,
            );
        }
    }
    x += 22.0;

    let right = rect.right() - 6.0;
    let took = match &call.outcome {
        AgentOutcome::Running => age_text(age),
        AgentOutcome::Done { ms } | AgentOutcome::Failed { ms, .. } => duration(*ms),
        AgentOutcome::NoAnswer => "no answer".to_owned(),
    };
    widgets::text(
        &painter,
        egui::pos2(right, y),
        Align2::RIGHT_CENTER,
        took,
        small.clone(),
        theme::FAINT,
        took_w,
    );
    let agent_right = (right - took_w - 6.0).max(x);
    let clamped_tool_w = tool_w.min((agent_right - x).max(0.0));
    widgets::text(
        &painter,
        egui::pos2(x, y),
        Align2::LEFT_CENTER,
        call.tool.as_str(),
        theme::semibold(12.5),
        theme::TEXT,
        clamped_tool_w,
    );
    x += clamped_tool_w + 6.0;

    let (who, who_color) = match entry.direction {
        Direction::Incoming => (format!("from {}", entry.from), theme::ACCENT),
        _ => (agent_name(&call.client).to_owned(), theme::FAINT),
    };
    let who_width = 120.0_f32.min((agent_right - x - 60.0).max(0.0));
    if who_width >= 28.0 {
        widgets::text(
            &painter,
            egui::pos2(agent_right, y),
            Align2::RIGHT_CENTER,
            who,
            small.clone(),
            who_color,
            who_width,
        );
    }

    let what = describe(entry);
    let who_reserve = if who_width >= 28.0 {
        who_width + 10.0
    } else {
        0.0
    };
    let width = (agent_right - who_reserve - x).max(0.0);
    if width >= 16.0 {
        widgets::text(
            &painter,
            egui::pos2(x, y),
            Align2::LEFT_CENTER,
            what.clone(),
            theme::regular(12.5),
            theme::MUTED,
            width,
        );
    }

    let response = response.on_hover_text(what);
    let activate = response.has_focus()
        && ui.input(|i| i.key_pressed(egui::Key::Enter) || i.key_pressed(egui::Key::Space));
    response.clicked() || activate
}

/// The expanded part of a row.
fn call_detail(ui: &mut Ui, entry: &Entry) {
    let call = entry.call;
    let left_margin = if ui.available_width() < 420.0 { 12 } else { 90 };
    egui::Frame::new()
        .fill(theme::RAISED)
        .corner_radius(CornerRadius::same(4))
        .inner_margin(egui::Margin {
            left: left_margin,
            right: 10,
            top: 4,
            bottom: 8,
        })
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            let line = |ui: &mut Ui, label: &str, value: RichText| {
                ui.horizontal_wrapped(|ui| {
                    ui.add_sized(
                        vec2(72.0, 16.0),
                        egui::Label::new(RichText::new(label).small().color(theme::FAINT)),
                    );
                    ui.add(egui::Label::new(value).wrap());
                });
            };
            let agent = if call.client.is_empty() {
                "unknown agent".to_owned()
            } else {
                call.client.clone()
            };
            line(
                ui,
                "Agent",
                RichText::new(format!("{agent} on {}", entry.from)),
            );
            let at = Duration::from_millis(call.at_ms);
            line(
                ui,
                "Asked at",
                RichText::new(crate::tailscale_log::utc(at)).color(theme::MUTED),
            );
            let status = match &call.outcome {
                AgentOutcome::Running => RichText::new("Still running").color(theme::ACCENT),
                AgentOutcome::Done { ms } => {
                    RichText::new(format!("Done in {}", duration(*ms))).color(theme::GREEN)
                }
                AgentOutcome::Failed {
                    ms,
                    exit_code,
                    error,
                } => {
                    let mut text = format!("Failed after {}", duration(*ms));
                    if let Some(code) = exit_code {
                        text += &format!(", exit code {code}");
                    }
                    if !error.is_empty() {
                        text += &format!(": {error}");
                    }
                    RichText::new(text).color(theme::RED)
                }
                AgentOutcome::NoAnswer => {
                    RichText::new("No answer: the agent's Computer Link process ended first")
                        .color(theme::FAINT)
                }
            };
            line(ui, "Status", status);
            if !call.arguments.is_empty() {
                line(
                    ui,
                    "Arguments",
                    RichText::new(&call.arguments)
                        .monospace()
                        .color(theme::TEXT),
                );
            }
            ui.label(
                RichText::new("Output isn't kept, only whether the call worked.")
                    .small()
                    .color(theme::FAINT),
            );
        });
}

/// Where the call went and what it asked for, in one line.
fn describe(entry: &Entry) -> String {
    let call = entry.call;
    let mut text = match entry.direction {
        Direction::Outgoing if call.device.is_empty() => String::new(),
        // The UI font has no arrows.
        Direction::Outgoing => format!("to {} · ", call.device),
        Direction::Itself => "here · ".to_owned(),
        Direction::Incoming => String::new(),
    };
    text += &arguments_summary(&call.arguments);
    text
}

/// Collapses newlines and control whitespace so single-line row previews never
/// show missing-glyph boxes for `\n` or `\t`.
fn compact_inline(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The arguments' values without the ones the row already shows.
fn arguments_summary(arguments: &str) -> String {
    let Ok(serde_json::Value::Object(fields)) = serde_json::from_str(arguments) else {
        return compact_inline(arguments);
    };
    let values: Vec<String> = fields
        .iter()
        .filter(|(name, _)| !matches!(name.as_str(), "device" | "port" | "via"))
        .map(|(_, value)| match value {
            serde_json::Value::String(text) => compact_inline(text),
            serde_json::Value::Array(items) => items
                .iter()
                .map(|item| {
                    item.as_str()
                        .map_or_else(|| compact_inline(&item.to_string()), compact_inline)
                })
                .collect::<Vec<_>>()
                .join(", "),
            other => compact_inline(&other.to_string()),
        })
        .collect();
    values.join(" · ")
}

/// A short name for an agent from its `initialize` client name.
fn agent_name(client: &str) -> &str {
    let lower = client.to_ascii_lowercase();
    if lower.starts_with("claude") {
        "Claude Code"
    } else if lower.starts_with("codex") {
        "Codex"
    } else if client.is_empty() {
        "Agent"
    } else {
        client.split_whitespace().next().unwrap_or(client)
    }
}

fn ago(age: Duration) -> String {
    format!("{} ago", age_text(age))
}

/// `age` in its largest whole unit, such as `4 min`.
fn age_text(age: Duration) -> String {
    let s = age.as_secs();
    match s {
        0..60 => format!("{s} s"),
        60..3600 => format!("{} min", s / 60),
        3600..86_400 => format!("{} h", s / 3600),
        _ => format!("{} d", s / 86_400),
    }
}

fn duration(ms: u64) -> String {
    if ms < 1000 {
        format!("{ms} ms")
    } else if ms < 60_000 {
        format!("{:.1} s", ms as f64 / 1000.0)
    } else {
        format!("{} min {} s", ms / 60_000, ms / 1000 % 60)
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(device: &str, at_ms: u64) -> AgentCall {
        AgentCall {
            at_ms,
            client: "codex 1".into(),
            tool: "run_command".into(),
            device: device.into(),
            arguments: format!(r#"{{"device":"{device}","command":"ls"}}"#),
            outcome: AgentOutcome::Done { ms: 5 },
        }
    }

    #[test]
    fn calls_from_and_to_the_selected_computer_are_listed_newest_first() {
        let mut computers = HashMap::new();
        computers.insert(
            "box-pc".to_owned(),
            Ok(AgentActivity {
                sessions: vec![],
                calls: vec![call("room-pc", 30), call("rbn", 20), call("box-pc", 10)],
            }),
        );
        computers.insert(
            "rbn".to_owned(),
            Ok(AgentActivity {
                sessions: vec![],
                calls: vec![
                    call("BOX-PC.", 25),
                    call("100.64.0.9", 15),
                    call("room-pc", 5),
                ],
            }),
        );
        computers.insert("macbook".to_owned(), Err("offline".into()));
        let aliases = vec!["box-pc".to_owned(), "100.64.0.9".to_owned()];
        let list = entries(&computers, "box-pc", &aliases);
        let seen: Vec<_> = list
            .iter()
            .map(|e| (e.from, e.call.at_ms, e.direction))
            .collect();
        assert_eq!(
            seen,
            [
                ("box-pc", 30, Direction::Outgoing),
                ("rbn", 25, Direction::Incoming),
                ("box-pc", 20, Direction::Outgoing),
                ("rbn", 15, Direction::Incoming),
                ("box-pc", 10, Direction::Itself),
            ]
        );
    }

    #[test]
    fn summaries_leave_out_what_the_row_already_shows() {
        assert_eq!(
            arguments_summary(r#"{"device":"pc","paths":["a","b"],"to":"C:/x","port":1}"#),
            "a, b · C:/x"
        );
        assert_eq!(
            arguments_summary(r#"{"device":"pc","command":"echo hi\n\tprintf ok\r\n"}"#),
            "echo hi printf ok"
        );
        assert_eq!(arguments_summary("not json…"), "not json…");
        assert_eq!(agent_name("claude-code 2.1"), "Claude Code");
        assert_eq!(agent_name("cursor-vscode 1.0"), "cursor-vscode");
    }
}
