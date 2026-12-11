//! Rows, labels and controls the launcher's pages share: devices, sessions,
//! transfers, this computer's hosting and the Tailscale chip.

use std::sync::Arc;

use eframe::egui::{
    self, Align2, Color32, CornerRadius, CursorIcon, Margin, Rect, RichText, Role, Sense, Stroke,
    Ui, Vec2, WidgetInfo, pos2, vec2,
};

use super::widgets::{self, Button, Icon, Kind};
use super::{AppState, Device, Gui, LOCAL_NETWORK_LABEL, LoadWatch, Session, theme};
use crate::load;
use crate::tailnet::{self, Node};
use crate::{hosting, media};

const SESSION_ROW: f32 = 52.0;
/// Extra height when a narrow session row puts its buttons under the name.
const SESSION_BUTTONS: f32 = 36.0;
const TRANSFER_ROW: f32 = 66.0;
/// The device filter's id, so the list's arrow keys know when it has focus.
pub(super) const FILTER: &str = "device_filter";
/// Whether `hosting::startup_status` says Host at sign-in is on but its
/// startup entry is missing, which turning the switch on fixes.
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
fn unregistered(status: &str) -> bool {
    cfg!(any(target_os = "linux", target_os = "macos", windows))
        && matches!(
            status,
            "Run cl config to register startup" | "Turn on Host at sign-in to register startup"
        )
}
/// The session window's shortcuts, as keys and what they do.
pub(super) const KEYS: [(&str, &str); 5] = [
    ("Ctrl+Alt+G", "mouse"),
    ("Ctrl+Alt+F", "fullscreen"),
    ("Ctrl+Alt+M", "mute"),
    ("Ctrl+Alt+S", "stats"),
    ("Ctrl+Alt+Q", "disconnect"),
];
pub(super) const SHORTCUTS: &str = "In the session window: Ctrl+Alt+G captures or releases the mouse, \
                         Ctrl+Alt+F toggles fullscreen, Ctrl+Alt+M mutes, Ctrl+Alt+S toggles \
                         the stats HUD and Ctrl+Alt+Q disconnects";

/// The primary action for a selected desktop host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DesktopPrimary {
    Connect,
    Show,
    TakeOver,
}

pub(super) fn desktop_primary(mine: bool, showable: bool, busy: bool) -> DesktopPrimary {
    if mine && showable {
        DesktopPrimary::Show
    } else if busy && !mine {
        DesktopPrimary::TakeOver
    } else {
        DesktopPrimary::Connect
    }
}

/// A snapshot of what Tailscale last reported, taken once per frame.
pub(super) struct Network {
    pub(super) me: Option<Node>,
    pub(super) error: Option<String>,
    pub(super) shields_up: bool,
    pub(super) devices: Arc<Vec<Device>>,
    pub(super) refreshing: bool,
    pub(super) probe_port: Option<u16>,
}

/// How a device's hosting state is shown: label, colour and background.
pub(super) fn state_style(state: &AppState) -> (&'static str, Color32, Color32) {
    match state {
        AppState::Ready => ("Hosting · ready", theme::GREEN, theme::GREEN_SOFT),
        AppState::Busy => ("In a session", theme::AMBER, theme::AMBER_SOFT),
        AppState::Checking => ("Checking", theme::AMBER, theme::AMBER_SOFT),
        AppState::Refused(_) => ("Refused", theme::RED, theme::RED_SOFT),
        AppState::NotHosting => ("Not hosting", theme::MUTED, theme::RAISED),
        AppState::Offline => ("Offline", theme::FAINT, theme::RAISED),
    }
}

pub(super) fn os_name(os: &str) -> &str {
    match os {
        "linux" => "Linux",
        "windows" => "Windows",
        "macos" | "macOS" | "darwin" => "macOS",
        other => other,
    }
}

pub(super) fn device_icon(os: &str) -> Icon {
    if os.eq_ignore_ascii_case("macos") {
        Icon::Laptop
    } else {
        Icon::Monitor
    }
}

/// Short commit (or "Older version") and colors for a hosting device's build.
pub(super) fn build_mark(device: &Device) -> Option<(String, Color32, String)> {
    use crate::update;
    if !matches!(device.app, AppState::Ready | AppState::Busy) {
        return None;
    }
    let ours = update::commit().map_or("an unknown commit", update::short);
    Some(match device.commit.as_deref() {
        Some(theirs) if update::differs(Some(theirs)) => (
            update::short(theirs).to_owned(),
            theme::AMBER,
            format!(
                "This computer runs {ours}. Computer Link checks GitHub when versions differ: \
                 Update to … appears at the top when this computer is behind, and the other \
                 computer updates itself the same way when it is."
            ),
        ),
        Some(theirs) => (
            update::short(theirs).to_owned(),
            theme::MUTED,
            format!("The same commit as this computer ({theirs})"),
        ),
        // Without this build's commit there is nothing to compare it with.
        None if update::commit().is_none() => return None,
        None => (
            "Older version".to_owned(),
            theme::AMBER,
            format!(
                "Its Computer Link doesn't report its commit, so it predates this computer's \
                 {ours}. Update Computer Link on it."
            ),
        ),
    })
}

/// The commit a hosting device runs, in amber when it isn't this build's.
pub(super) fn build_label(ui: &mut Ui, device: &Device) {
    let Some((text, color, hover)) = build_mark(device) else {
        return;
    };
    // Only the short commit. A "Runs …" prefix truncated the
    // hash away in the card subtitle next to the path.
    ui.add(egui::Label::new(RichText::new(text).color(color).monospace()).truncate())
        .on_hover_text(hover);
}

pub(super) fn path_label(path: &tailnet::Path) -> (String, Color32) {
    match path {
        tailnet::Path::Direct(_) => ("Direct".into(), theme::FAINT),
        tailnet::Path::Relay(region) => (format!("Relay ({region})"), theme::AMBER),
        tailnet::Path::Unknown => ("No path yet".into(), theme::FAINT),
    }
}

/// An error's outermost message without the causes `{:#}` appends, such as
/// `update: could not check` for `update: could not check: could not check
/// GitHub: fatal: …`. Other lines are kept whole, since a session's status
/// can contain `: ` too. The full text stays in the activity log.
pub(super) fn headline(line: &str) -> &str {
    let (tag, rest) = match line.split_once(": ") {
        Some((tag, rest)) if !tag.contains(' ') => (tag.len() + 2, rest),
        _ => (0, line),
    };
    let lower = rest.to_ascii_lowercase();
    let error = ["could not ", "couldn't ", "failed ", "error"]
        .iter()
        .any(|start| lower.starts_with(start));
    match rest.find(": ") {
        Some(cause) if error => &line[..tag + cause],
        _ => line,
    }
}

/// Why no computers are listed.
pub(super) fn no_devices_yet(net: &Network) -> &'static str {
    if net.error.is_some() {
        "Devices appear here once Tailscale is connected."
    } else if net.refreshing {
        "Looking for devices…"
    } else {
        "No other computers signed in to your tailnet yet."
    }
}

impl Gui {
    pub(super) fn take_dropped_files(&mut self, ctx: &egui::Context) {
        let paths: Vec<std::path::PathBuf> = ctx
            .input(|i| i.raw.dropped_files.clone())
            .into_iter()
            .map(|f| f.path().to_path_buf())
            .collect();
        if paths.is_empty() {
            return;
        }
        if let Some(browser) = &self.two_pane {
            let target = browser.device.clone();
            let dest = browser
                .remote_path()
                .map(str::to_owned)
                .or_else(|| self.send_folders.get(&target).cloned());
            self.send_paths_to_replace(ctx, target.clone(), target, paths, dest);
        } else if !self.selection.device.is_empty() {
            let target = self.selection.device.clone();
            let dest = self.send_folders.get(&target).cloned();
            self.open_two_pane(ctx, target.clone());
            self.send_paths_to_replace(ctx, target.clone(), target, paths, dest);
        }
    }

    pub(super) fn search_field(&mut self, ui: &mut Ui, net: &Network) {
        egui::Frame::new()
            .fill(theme::BG)
            .stroke(Stroke::new(1.0, theme::LINE_STRONG))
            .corner_radius(8.0)
            .inner_margin(Margin::symmetric(10, 5))
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    ui.spacing_mut().interact_size.y = 20.0;
                    ui.set_height(24.0);
                    widgets::icon(ui, Icon::Search, 15.0, theme::FAINT);
                    let shortcut = if cfg!(target_os = "macos") {
                        "⌘K"
                    } else {
                        "Ctrl K"
                    };
                    let clear = Button::icon_only(Icon::Close, "Clear filter").height(24.0);
                    // Leave the gap egui inserts before the chip, or the key cap
                    // draws past the end of the field.
                    let trailing = if self.filter.is_empty() {
                        widgets::key_width(ui, shortcut)
                    } else {
                        clear.width(ui)
                    };
                    let width =
                        (ui.available_width() - trailing - ui.spacing().item_spacing.x).max(0.0);
                    let search = ui
                        .add(
                            egui::TextEdit::singleline(&mut self.filter)
                                .id(egui::Id::unique(FILTER))
                                .hint_text("Filter devices")
                                .frame(egui::Frame::NONE)
                                .margin(Margin::ZERO)
                                .min_size(vec2(0.0, 20.0))
                                .align(egui::Align2::LEFT_CENTER)
                                .desired_width(width),
                        )
                        .accessible_name("Filter devices");
                    if self.filter.is_empty() {
                        widgets::key(ui, shortcut);
                    } else if ui.add(clear).clicked() {
                        self.filter.clear();
                        search.request_focus();
                        return;
                    }
                    if !self.terminal.has_focus(ui.ctx())
                        && ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::K))
                    {
                        search.request_focus();
                    }
                    // Escape clears the filter, as well as leaving the field.
                    if search.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Escape)) {
                        self.filter.clear();
                    }
                    let enter =
                        search.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    self.list_keys(ui, net, enter);
                });
            });
    }

    /// The devices the list shows, in its order: grouped by state, and
    /// matching `query` when it isn't empty.
    pub(super) fn listed<'a>(
        &self,
        net: &'a Network,
        query: &str,
    ) -> Vec<(&'static str, Vec<&'a Device>)> {
        let query = query.trim().to_lowercase();
        [
            ("READY", AppState::Ready),
            ("IN A SESSION", AppState::Busy),
            ("CHECKING", AppState::Checking),
            ("NOT HOSTING", AppState::NotHosting),
            ("REFUSED", AppState::Refused(String::new())),
            ("OFFLINE", AppState::Offline),
        ]
        .into_iter()
        .map(|(title, group)| {
            let rows: Vec<_> = net
                .devices
                .iter()
                .filter(|d| {
                    let state = d.state(self.remote_port, net.probe_port);
                    std::mem::discriminant(state) == std::mem::discriminant(&group)
                        && (query.is_empty()
                            || format!(
                                "{} {} {:?}",
                                d.node.dns(),
                                d.node.short_name(),
                                d.node.tailscale_ips
                            )
                            .to_lowercase()
                            .contains(&query))
                })
                .collect();
            (title, rows)
        })
        .filter(|(_, rows)| !rows.is_empty())
        .collect()
    }

    /// Selects a computer by name or IP, for one that is not in the list.
    pub(super) fn manual_address(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            let select = Button::new("Open");
            let width = ui.available_width() - select.width(ui) - ui.spacing().item_spacing.x;
            let edit = ui
                .add(
                    egui::TextEdit::singleline(&mut self.address)
                        .hint_text("Tailscale name or 100.x.y.z")
                        .margin(Margin::symmetric(8, 6))
                        .desired_width(width.min(260.0) - 16.0),
                )
                .accessible_name("Computer address");
            let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let target = self.address.trim().to_owned();
            let clicked = ui
                .add_enabled(!target.is_empty(), select)
                .on_hover_text("Show this computer's controls, to connect or send files to it")
                .clicked();
            if (clicked || enter) && !target.is_empty() {
                self.select_device(&target, true);
            }
        });
    }

    pub(super) fn host_card(&mut self, ui: &mut Ui) {
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        let hosting = self.host.active();
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        let changing = self.host_job.is_running();
        widgets::surface().inner_margin(12.0).show(ui, |ui| {
            ui.set_width(ui.available_width());
            let (text, detail, color) = match &self.host {
                hosting::State::Stopped => ("Hosting stopped", "", theme::FAINT),
                hosting::State::Starting => ("Starting host…", "", theme::AMBER),
                hosting::State::Waiting(why) => {
                    ("Waiting for Tailscale", why.as_str(), theme::AMBER)
                }
                hosting::State::Ready(addr) => {
                    ("Ready for connections", addr.as_str(), theme::GREEN)
                }
                hosting::State::Busy(who) => {
                    ("Desktop session in progress", who.as_str(), theme::GREEN)
                }
                hosting::State::Blocked(why) => ("Hosting blocked", why.as_str(), theme::RED),
            };
            // Linux, Windows and macOS have a background host whose state the launcher can read.
            if cfg!(any(target_os = "linux", windows, target_os = "macos")) {
                ui.horizontal(|ui| {
                    widgets::dot(ui, color);
                    ui.label(RichText::new(text).font(theme::semibold(13.0)));
                });
                if !detail.is_empty() {
                    let detail_text = RichText::new(detail).small().color(theme::MUTED);
                    ui.add(egui::Label::new(detail_text).truncate())
                        .on_hover_text(detail);
                }
            } else {
                #[cfg(not(any(target_os = "linux", windows, target_os = "macos")))]
                self.foreground_host_controls(ui);
            }
            let host_transfers = self.active_host_transfers();
            if !host_transfers.is_empty() {
                let incoming = host_transfers
                    .iter()
                    .filter(|t| t.direction == crate::transfer::Direction::Incoming)
                    .count();
                let outgoing = host_transfers.len() - incoming;
                let summary = match (incoming, outgoing) {
                    (1, 0) => "Receiving 1 file".to_owned(),
                    (n, 0) => format!("Receiving {n} files"),
                    (0, 1) => "Sending 1 file".to_owned(),
                    (0, n) => format!("Sending {n} files"),
                    (a, b) => format!("{} active transfers", a + b),
                };
                let max_eta = host_transfers.iter().filter_map(|t| t.eta_secs).max();
                let line = match max_eta {
                    Some(secs) => format!("{summary} · {}", crate::transfer::format_eta(secs)),
                    None => summary,
                };
                let hover = host_transfers
                    .iter()
                    .map(|t| match t.direction {
                        crate::transfer::Direction::Incoming => {
                            format!("{} → this computer: {} (to {})", t.peer, t.file, t.folder)
                        }
                        crate::transfer::Direction::Outgoing => {
                            format!("this computer → {}: {} (from {})", t.peer, t.file, t.folder)
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                ui.horizontal(|ui| {
                    widgets::dot(
                        ui,
                        if incoming > 0 {
                            theme::GREEN
                        } else {
                            theme::ACCENT
                        },
                    );
                    ui.add(
                        egui::Label::new(RichText::new(line).small().color(theme::TEXT)).truncate(),
                    )
                    .on_hover_text(hover);
                });
            }
            #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
            {
                let mut enabled = self.settings.autostart && self.registration == "Enabled";
                ui.horizontal(|ui| {
                    let toggle = widgets::switch(&mut enabled, "Host at sign-in");
                    if ui.add_enabled(!changing, toggle).changed() {
                        self.host_action(ui.ctx(), hosting::set_autostart(enabled));
                    }
                });
                if unregistered(&self.registration) {
                    // The switch registers it, as `cl config` would.
                    let text = RichText::new("Not registered yet. Turn this on to register it.")
                        .small()
                        .color(theme::MUTED);
                    ui.add(egui::Label::new(text).wrap());
                } else if !matches!(self.registration.as_str(), "" | "Off" | "Enabled") {
                    let text = RichText::new(&self.registration)
                        .small()
                        .color(theme::MUTED);
                    ui.add(egui::Label::new(text).wrap());
                }
            }
            ui.add_space(2.0);
            ui.horizontal_wrapped(|ui| {
                #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
                {
                    let action = if hosting {
                        "Stop hosting"
                    } else {
                        "Start hosting"
                    };
                    if ui.add_enabled(!changing, Button::new(action)).clicked() {
                        if hosting {
                            self.host_action(ui.ctx(), hosting::stop());
                        } else {
                            self.host_action(ui.ctx(), hosting::start());
                        }
                    }
                }
                let phone = Button::new("Phone panel").kind(Kind::Ghost);
                if ui
                    .add(phone)
                    .on_hover_text("Control sleep, wake, restart and shutdown from your phone")
                    .clicked()
                {
                    self.phone_panel = Some(Default::default());
                }
            });
        });
    }
}

/// Whether Tailscale is connected and as whom. Clicking it opens the
/// Tailscale configuration dialog. Narrower than 1000 points it leaves out
/// the address, and narrower than 700 the "Tailscale" label.
pub(super) fn tailscale_chip(ui: &mut Ui, net: &Network, width: f32) -> bool {
    let frame = egui::Frame::new()
        .stroke(Stroke::new(
            1.0,
            if net.shields_up && net.error.is_none() {
                theme::AMBER
            } else {
                theme::CONTROL_BORDER
            },
        ))
        .corner_radius(14.0)
        .inner_margin(Margin::symmetric(10, 4))
        .show(ui, |ui| {
            ui.spacing_mut().interact_size.y = 18.0;
            // Laid out from the right, so the last item is added first.
            ui.horizontal(|ui| match (&net.me, &net.error) {
                (_, Some(error)) => {
                    let width = (ui.available_width() - 40.0).clamp(60.0, 420.0);
                    ui.scope(|ui| {
                        ui.set_max_width(width);
                        let text = RichText::new(error).small().color(theme::RED);
                        ui.add(egui::Label::new(text).truncate().selectable(false));
                    });
                    widgets::dot(ui, theme::RED);
                }
                (Some(me), None) if net.shields_up => {
                    ui.add(
                        egui::Label::new(
                            RichText::new("Incoming blocked")
                                .small()
                                .color(theme::AMBER),
                        )
                        .selectable(false),
                    );
                    let name = RichText::new(me.short_name()).font(theme::semibold(12.0));
                    ui.add(egui::Label::new(name).truncate().selectable(false));
                    if width >= 700.0 {
                        ui.add(
                            egui::Label::new(
                                RichText::new("Tailscale").small().color(theme::MUTED),
                            )
                            .selectable(false),
                        );
                    }
                    widgets::dot(ui, theme::AMBER);
                }
                (Some(me), None) => {
                    if width >= 1000.0
                        && let Some(ip) = me.ipv4()
                    {
                        ui.add(
                            egui::Label::new(
                                RichText::new(ip.to_string())
                                    .monospace()
                                    .color(theme::MUTED),
                            )
                            .selectable(false),
                        );
                    }
                    let name = RichText::new(me.short_name()).font(theme::semibold(12.0));
                    ui.add(egui::Label::new(name).truncate().selectable(false));
                    if width >= 700.0 {
                        ui.add(
                            egui::Label::new(
                                RichText::new("Tailscale").small().color(theme::MUTED),
                            )
                            .selectable(false),
                        );
                    }
                    widgets::dot(ui, theme::GREEN);
                }
                (None, None) => {
                    let text = RichText::new("Checking Tailscale…")
                        .small()
                        .color(theme::MUTED);
                    ui.add(egui::Label::new(text).selectable(false));
                    widgets::dot(ui, theme::AMBER);
                }
            });
        });
    let response = ui
        .interact(
            frame.response.rect,
            ui.scope_id().with("tailscale_chip"),
            Sense::click(),
        )
        .on_hover_cursor(CursorIcon::PointingHand);
    response.widget_info(|| WidgetInfo::labeled(Role::Button, true, "Configure Tailscale"));
    if response.has_focus() {
        ui.painter().rect_stroke(
            frame.response.rect.expand(1.5),
            CornerRadius::same(15),
            Stroke::new(2.0, theme::ACCENT),
            egui::StrokeKind::Outside,
        );
    } else if response.hovered() {
        ui.painter().rect_stroke(
            frame.response.rect,
            CornerRadius::same(14),
            Stroke::new(1.0, theme::FAINT),
            egui::StrokeKind::Inside,
        );
    }
    let hover = match (&net.me, &net.error) {
        (_, Some(error)) => format!("{error}\nClick to configure Tailscale."),
        (Some(me), None) if net.shields_up => format!(
            "Tailscale is connected as {}, but Shields Up is blocking incoming connections. Click to configure Tailscale.",
            me.short_name()
        ),
        (Some(me), None) => {
            let ip = me.ipv4().map(|ip| format!(" at {ip}")).unwrap_or_default();
            format!(
                "Tailscale is connected: this is {}{ip}. Click to configure Tailscale.",
                me.short_name()
            )
        }
        (None, None) => "Click to configure Tailscale.".to_owned(),
    };
    response.on_hover_text(hover).clicked()
}

impl Gui {
    /// Live stream fps for this launcher's desktop session on `device`, if any.
    pub(super) fn live_desktop_fps(&mut self, device: &str) -> Option<f64> {
        self.sessions.iter_mut().find_map(|session| {
            (session.device == device && session.is_desktop() && session.proc.running())
                .then(|| session.proc.status().stream_stats.map(|s| s.fps))
                .flatten()
        })
    }

    /// Watches `device`'s load, or stops when `None`, and returns the latest
    /// reading. A new route or port reconnects.
    pub(super) fn follow_load(
        &mut self,
        ctx: &egui::Context,
        device: Option<&str>,
    ) -> Option<load::Reading> {
        let Some(device) = device else {
            self.load = None;
            return None;
        };
        let (port, route) = (self.remote_port, self.route);
        let current = self
            .load
            .as_ref()
            .is_some_and(|l| (l.device.as_str(), l.port, l.route) == (device, port, route));
        if !current {
            let ctx = ctx.clone();
            let watcher = load::Watcher::start(
                self.rt.handle(),
                device.to_owned(),
                port,
                route,
                move || ctx.request_repaint(),
            );
            self.load = Some(LoadWatch {
                device: device.to_owned(),
                port,
                route,
                watcher,
            });
        }
        self.load.as_ref().and_then(|l| l.watcher.latest())
    }
}

fn route_badge(route: &str, relayed: bool) -> Option<(&str, Color32, Color32)> {
    match route {
        "" => None,
        "Tailscale" if relayed => Some(("Tailscale relay", theme::AMBER, theme::AMBER_SOFT)),
        "LAN" => Some((LOCAL_NETWORK_LABEL, theme::GREEN, theme::GREEN_SOFT)),
        "Wi-Fi" | "Ethernet" | "LAN + Wi-Fi" => Some((route, theme::GREEN, theme::GREEN_SOFT)),
        _ => Some((route, theme::MUTED, theme::RAISED)),
    }
}

fn session_action(running: bool, desktop: bool) -> (&'static str, Kind) {
    match (running, desktop) {
        (false, _) => ("Dismiss", Kind::Ghost),
        (true, true) => ("Disconnect", Kind::Danger),
        _ => ("Stop", Kind::Normal),
    }
}

enum ColumnCommand {
    Show,
    Mute,
    Primary,
}

/// A session in the dock. Show and Mute move under the name
/// when they would cover it.
pub(super) fn session_row_column(
    ui: &mut Ui,
    session: &mut Session,
    launcher_xid: Option<u32>,
) -> bool {
    let running = session.proc.running();
    let status = session.proc.status();
    let state = session.proc.display_state(running, &status);
    let waiting = state.starts_with("Connecting") || state.starts_with("No shared");
    let desktop = running && session.is_desktop();
    let (action, kind) = session_action(running, session.is_desktop());
    let primary_tip = if desktop {
        "Ctrl+Alt+Q in the session window".to_owned()
    } else {
        String::new()
    };

    let mut commands = Vec::new();
    if desktop && !status.route.is_empty() {
        commands.push((
            Button::new("Show"),
            format!("Ask the system to show {}'s session window", session.device),
            ColumnCommand::Show,
        ));
    }
    if desktop && status.audio {
        let label = if status.muted { "Unmute" } else { "Mute" };
        commands.push((
            Button::new(label),
            "Ctrl+Alt+M in the session window".to_owned(),
            ColumnCommand::Mute,
        ));
    }
    commands.push((
        Button::new(action).kind(kind),
        primary_tip,
        ColumnCommand::Primary,
    ));

    let gap = 8.0;
    let buttons_w: f32 = commands
        .iter()
        .map(|(button, _, _)| button.width(ui))
        .sum::<f32>()
        + gap * commands.len().saturating_sub(1) as f32;
    let name_room = ui.available_width() - 48.0 - buttons_w;
    let stacked = name_room < 72.0;
    let height = if stacked {
        SESSION_ROW + SESSION_BUTTONS
    } else {
        SESSION_ROW
    };
    let (rect, response) = widgets::row(ui, height, Sense::hover());
    let painter = ui.painter();
    let text_mid = if stacked {
        rect.top() + SESSION_ROW / 2.0
    } else {
        rect.center().y
    };
    let dot = if !running {
        theme::FAINT
    } else if waiting {
        theme::AMBER
    } else {
        theme::GREEN
    };
    painter.circle_filled(pos2(rect.left() + 18.0, text_mid), 4.0, dot);

    let name_x = rect.left() + 34.0;
    let text_right = if stacked {
        rect.right() - 14.0
    } else {
        rect.right() - 14.0 - buttons_w - gap
    };
    let name_w = (text_right - name_x).max(0.0);
    widgets::text(
        painter,
        pos2(name_x, text_mid - 9.0),
        Align2::LEFT_CENTER,
        session.device.clone(),
        theme::semibold(13.0),
        if running { theme::TEXT } else { theme::MUTED },
        name_w,
    );

    let badge = route_badge(&status.route, status.relayed);
    let badge_w = badge
        .map(|(label, _, _)| widgets::text_width(ui, label, theme::semibold(11.0)).ceil() + 14.0)
        .unwrap_or(0.0);
    let badge_gap = if badge_w > 0.0 { 6.0 } else { 0.0 };
    let detail_w = (name_w - badge_w - badge_gap).max(0.0);
    let font = theme::regular(11.5);
    let with_size = if status.size.is_empty() {
        None
    } else {
        Some(format!("{} · {} · {state}", session.mode, status.size))
    };
    let candidates = [
        with_size,
        Some(format!("{} · {state}", session.mode)),
        Some(state.clone()),
    ];
    let detail = candidates
        .into_iter()
        .flatten()
        .find(|line| widgets::text_width(ui, line, font.clone()) <= detail_w)
        .unwrap_or_else(|| state.clone());
    let drawn = widgets::text(
        painter,
        pos2(name_x, text_mid + 10.0),
        Align2::LEFT_CENTER,
        detail,
        font,
        theme::MUTED,
        detail_w,
    );
    if let Some((label, color, fill)) = badge
        && name_w >= badge_w
    {
        let x = if detail_w > 8.0 {
            drawn.right() + badge_gap
        } else {
            name_x
        };
        widgets::paint_badge(painter, pos2(x, text_mid + 10.0), label, color, fill);
    }

    let details = [state.as_str(), &status.stats, &status.files]
        .into_iter()
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    if !details.is_empty() {
        response.on_hover_text(details);
    }

    let mut right = rect.right() - 14.0;
    let button_y = if stacked {
        rect.bottom() - 32.0
    } else {
        rect.center().y - 14.0
    };
    let mut show = false;
    let mut mute = false;
    let mut primary = false;
    for (button, tip, command) in commands.into_iter().rev() {
        let width = button.width(ui);
        right -= width;
        let button_rect = Rect::from_min_size(pos2(right, button_y), vec2(width, 28.0));
        let mut response = widgets::place(ui, button_rect, button);
        if !tip.is_empty() {
            response = response.on_hover_text(tip);
        }
        if response.clicked() {
            match command {
                ColumnCommand::Show => show = true,
                ColumnCommand::Mute => mute = true,
                ColumnCommand::Primary => primary = true,
            }
        }
        right -= gap;
    }
    if show {
        session.proc.show_window(launcher_xid);
    }
    if mute {
        session
            .proc
            .command(if status.muted { "unmute" } else { "mute" });
    }
    if primary {
        if running {
            session.proc.stop();
        } else {
            return true;
        }
    }
    false
}

struct TransferRowView<'a> {
    dot: Color32,
    from: &'a str,
    to: &'a str,
    file: String,
    arrow_color: Color32,
    badge: Option<(&'a str, Color32, Color32)>,
    top_right: String,
    top_right_color: Color32,
    top_right_bold: bool,
    destination: String,
    progress_text: String,
    percent: Option<u8>,
    bar_color: Color32,
    hover: String,
}

fn paint_transfer_row(
    painter: &egui::Painter,
    rect: Rect,
    content_right: f32,
    view: &TransferRowView<'_>,
) {
    let left = rect.left() + 34.0;
    let right = content_right.max(left + 40.0);
    let top_y = rect.top() + 18.0;
    let mid_y = rect.top() + 38.0;
    let bar_y = rect.bottom() - 11.0;

    painter.circle_filled(pos2(rect.left() + 18.0, rect.top() + 26.0), 4.0, view.dot);

    // Top right: ETA or status.
    let top_right_font = if view.top_right_bold {
        theme::mono(12.0)
    } else {
        theme::regular(12.0)
    };
    let top_right_rect = if !view.top_right.is_empty() {
        widgets::text(
            painter,
            pos2(right, top_y),
            Align2::RIGHT_CENTER,
            view.top_right.clone(),
            top_right_font,
            view.top_right_color,
            ((right - left) * 0.42).max(60.0),
        )
    } else {
        Rect::from_min_size(pos2(right, top_y), Vec2::ZERO)
    };
    let top_limit = top_right_rect.left() - 12.0;

    // Top left: A -> B · file [badge]
    let mut cursor = left;
    let from_rect = widgets::text(
        painter,
        pos2(cursor, top_y),
        Align2::LEFT_CENTER,
        view.from,
        theme::semibold(13.0),
        theme::TEXT,
        ((top_limit - cursor) * 0.35).max(40.0),
    );
    cursor = from_rect.right() + 5.0;
    if cursor + 18.0 < top_limit {
        let arrow = Rect::from_center_size(pos2(cursor + 6.5, top_y), Vec2::splat(13.0));
        widgets::paint_icon(painter, arrow, Icon::Arrow, view.arrow_color);
        cursor += 18.0;
        let to_rect = widgets::text(
            painter,
            pos2(cursor, top_y),
            Align2::LEFT_CENTER,
            view.to,
            theme::semibold(13.0),
            theme::TEXT,
            ((top_limit - cursor) * 0.45).max(40.0),
        );
        cursor = to_rect.right() + 6.0;
    }
    let reserve_badge = if view.badge.is_some() && top_limit - cursor > 170.0 {
        104.0
    } else {
        0.0
    };
    if !view.file.is_empty() && top_limit - cursor - reserve_badge > 36.0 {
        let file_rect = widgets::text(
            painter,
            pos2(cursor, top_y),
            Align2::LEFT_CENTER,
            format!("· {}", view.file),
            theme::regular(12.5),
            theme::MUTED,
            top_limit - cursor - reserve_badge,
        );
        cursor = file_rect.right() + 8.0;
    }
    if let Some((label, color, fill)) = view.badge
        && top_limit - cursor > 84.0
    {
        widgets::paint_badge(painter, pos2(cursor, top_y), label, color, fill);
    }

    // Middle right: percentage, bytes, speed.
    let mid_right_rect = if !view.progress_text.is_empty() {
        widgets::text(
            painter,
            pos2(right, mid_y),
            Align2::RIGHT_CENTER,
            view.progress_text.clone(),
            theme::mono(11.5),
            theme::MUTED,
            ((right - left) * 0.55).max(80.0),
        )
    } else {
        Rect::from_min_size(pos2(right, mid_y), Vec2::ZERO)
    };
    let mid_limit = mid_right_rect.left() - 12.0;

    // Middle left: destination folder on target computer.
    if !view.destination.is_empty() && mid_limit > left + 30.0 {
        widgets::text(
            painter,
            pos2(left, mid_y),
            Align2::LEFT_CENTER,
            view.destination.clone(),
            theme::regular(11.5),
            theme::FAINT,
            mid_limit - left,
        );
    }

    // Progress bar along the bottom of the row.
    let track = Rect::from_min_max(pos2(left, bar_y), pos2(right, bar_y + 4.0));
    painter.rect_filled(track, CornerRadius::same(2), theme::RAISED);
    if let Some(pct) = view.percent {
        let frac = (pct.min(100) as f32) / 100.0;
        let fill_w = if pct == 0 {
            0.0
        } else {
            (track.width() * frac).max(4.0).min(track.width())
        };
        if fill_w > 0.0 {
            let filled = Rect::from_min_size(track.min, vec2(fill_w, track.height()));
            painter.rect_filled(filled, CornerRadius::same(2), view.bar_color);
        }
    }
}

/// An outgoing `File transfer` or `Folder sync` session row with `A → B`
/// direction, destination, progress bar and ETA. Returns whether dismissed.
pub(super) fn transfer_session_row(ui: &mut Ui, session: &mut Session, me: &str) -> bool {
    let running = session.proc.running();
    let status = session.proc.status();
    let state = session.proc.display_state(running, &status);
    let waiting = state.starts_with("Connecting") || state.starts_with("No shared");
    let failed = status.error.is_some()
        || (!running && !session.proc.stopped && state.starts_with("Stopped ("));

    let (rect, response) = widgets::row(ui, TRANSFER_ROW, Sense::hover());

    let (action, kind) = if running {
        ("Stop", Kind::Normal)
    } else {
        ("Dismiss", Kind::Ghost)
    };
    let button = Button::new(action).kind(kind);
    let button_size = vec2(button.width(ui), 28.0);
    let button_rect = Rect::from_min_size(
        pos2(rect.right() - 14.0 - button_size.x, rect.center().y - 14.0),
        button_size,
    );

    let transfer = status.transfer.as_ref();
    let pull = transfer.is_some_and(|t| t.pull);
    let remote = transfer
        .map(|t| t.remote.as_str())
        .filter(|r| !r.is_empty())
        .unwrap_or(session.device.as_str());
    let (from, to) = if pull { (remote, me) } else { (me, remote) };

    let mut file = transfer.map(|t| t.file.clone()).unwrap_or_default();
    if let Some(t) = transfer
        && let Some(total) = t.item_total
        && total > 1
    {
        if let Some(idx) = t.item_index {
            file = format!("{file} ({idx} of {total})");
        } else if !file.is_empty() {
            file = format!("{file} ({total} items)");
        }
    }

    let destination = transfer
        .map(|t| t.destination.as_str())
        .filter(|d| !d.is_empty())
        .map(|d| format!("To {to}: {d}"))
        .unwrap_or_else(|| session.mode.to_owned());

    let badge = match status.route.as_str() {
        "" => None,
        "Tailscale" if status.relayed => Some(("Tailscale relay", theme::AMBER, theme::AMBER_SOFT)),
        "LAN" => Some((LOCAL_NETWORK_LABEL, theme::GREEN, theme::GREEN_SOFT)),
        route @ ("Wi-Fi" | "Ethernet" | "LAN + Wi-Fi") => {
            Some((route, theme::GREEN, theme::GREEN_SOFT))
        }
        route => Some((route, theme::MUTED, theme::RAISED)),
    };

    let percent = if !running && !failed && !session.proc.stopped {
        Some(100)
    } else {
        transfer.and_then(|t| t.percent)
    };

    let (top_right, top_right_color, top_right_bold) = if running {
        if let Some(eta) = transfer.map(|t| t.eta.as_str()).filter(|e| !e.is_empty()) {
            (eta.to_owned(), theme::TEXT, true)
        } else {
            (state.clone(), theme::MUTED, false)
        }
    } else if failed {
        (state.clone(), theme::RED, false)
    } else if session.proc.stopped {
        ("Stopped".to_owned(), theme::MUTED, false)
    } else {
        ("Done".to_owned(), theme::GREEN, true)
    };

    let progress_text = if running {
        match (percent, transfer.map(|t| t.progress.as_str())) {
            (Some(pct), Some(p)) if !p.is_empty() => format!("{pct}% · {p}"),
            (Some(pct), _) => format!("{pct}%"),
            (None, Some(p)) if !p.is_empty() => p.to_owned(),
            _ => status.files.clone(),
        }
    } else if !status.files.is_empty() {
        status.files.clone()
    } else {
        state.clone()
    };

    let dot = if failed {
        theme::RED
    } else if !running {
        theme::FAINT
    } else if waiting {
        theme::AMBER
    } else {
        theme::GREEN
    };
    let bar_color = if failed {
        theme::RED
    } else if !running && !session.proc.stopped {
        theme::GREEN
    } else {
        theme::ACCENT
    };

    let mut hover_lines = vec![format!("{from} → {to}")];
    if !file.is_empty() {
        hover_lines.push(format!("File: {file}"));
    }
    if running && let Some(path) = transfer.and_then(|t| t.active_path()) {
        hover_lines.push(path);
    }
    if !destination.is_empty() {
        hover_lines.push(destination.clone());
    }
    if !progress_text.is_empty() {
        hover_lines.push(progress_text.clone());
    }
    if !top_right.is_empty() {
        hover_lines.push(top_right.clone());
    }
    if !status.files.is_empty() && status.files != progress_text {
        hover_lines.push(status.files.clone());
    }

    let view = TransferRowView {
        dot,
        from,
        to,
        file,
        arrow_color: if running { theme::ACCENT } else { theme::FAINT },
        badge,
        top_right,
        top_right_color,
        top_right_bold,
        destination,
        progress_text,
        percent,
        bar_color,
        hover: hover_lines.join("\n"),
    };
    paint_transfer_row(ui.painter(), rect, button_rect.left() - 14.0, &view);
    response.on_hover_text(view.hover);

    if widgets::place(ui, button_rect, button).clicked() {
        if running {
            session.proc.stop();
        } else {
            return true;
        }
    }
    false
}

/// A live file transfer running on this computer's host (initiated by another
/// computer sending files here or downloading files from here).
pub(super) fn host_transfer_row(ui: &mut Ui, transfer: &crate::transfer::ActiveTransfer, me: &str) {
    let (rect, response) = widgets::row(ui, TRANSFER_ROW, Sense::hover());
    let incoming = transfer.direction == crate::transfer::Direction::Incoming;
    let (from, to) = if incoming {
        (transfer.peer.as_str(), me)
    } else {
        (me, transfer.peer.as_str())
    };
    let pct = if transfer.total > 0 {
        transfer
            .done
            .saturating_mul(100)
            .checked_div(transfer.total)
            .map_or(0, |p| p.min(100) as u8)
    } else {
        transfer.done.min(100) as u8
    };
    let (top_right, top_right_color, top_right_bold) = match transfer.eta_secs {
        Some(secs) => (crate::transfer::format_eta(secs), theme::TEXT, true),
        None => (
            if incoming {
                "Receiving…".to_owned()
            } else {
                "Sending…".to_owned()
            },
            theme::MUTED,
            false,
        ),
    };
    let progress_text = if transfer.total > 0 && transfer.bytes_per_sec > 0 {
        format!(
            "{pct}% · {} of {} · {}/s",
            crate::transfer::size(transfer.done),
            crate::transfer::size(transfer.total),
            crate::transfer::size(transfer.bytes_per_sec),
        )
    } else if transfer.total > 0 {
        format!(
            "{pct}% · {} of {}",
            crate::transfer::size(transfer.done),
            crate::transfer::size(transfer.total),
        )
    } else {
        format!("{pct}%")
    };
    let destination = if incoming {
        format!("Saving to {me}: {}", transfer.folder)
    } else {
        format!("From {me}: {}", transfer.folder)
    };
    let (badge, dot, bar_color) = if incoming {
        (
            Some(("Incoming", theme::GREEN, theme::GREEN_SOFT)),
            theme::GREEN,
            theme::GREEN,
        )
    } else {
        (
            Some(("Sending", theme::ACCENT, theme::ACCENT_SOFT)),
            theme::ACCENT,
            theme::ACCENT,
        )
    };
    let hover = format!(
        "{from} → {to}\nFile: {}\n{destination}\n{progress_text}\n{top_right}",
        transfer.file
    );
    let view = TransferRowView {
        dot,
        from,
        to,
        file: transfer.file.clone(),
        arrow_color: if incoming {
            theme::GREEN
        } else {
            theme::ACCENT
        },
        badge,
        top_right,
        top_right_color,
        top_right_bold,
        destination,
        progress_text,
        percent: Some(pct),
        bar_color,
        hover,
    };
    paint_transfer_row(ui.painter(), rect, rect.right() - 14.0, &view);
    response.on_hover_text(view.hover);
}

pub(super) fn port_setting(ui: &mut Ui, label: &str, port: &mut u16) {
    let label = ui.label(RichText::new(label).color(theme::MUTED));
    ui.add(
        egui::DragValue::new(port)
            .range(1..=u16::MAX)
            .update_while_editing(false),
    )
    .labelled_by(label.id);
}

pub(super) fn codec_setting(ui: &mut Ui, label: &str, value: &mut String, candidates: &[&str]) {
    let kind = if label.eq_ignore_ascii_case("decoder") {
        "decoder"
    } else {
        "encoder"
    };
    let automatic = format!(
        "Try each available {kind} in preference order, hardware first. \
         Falls back when startup or playback fails."
    );
    let label = ui
        .label(RichText::new(label).color(theme::MUTED))
        .on_hover_text(if kind == "decoder" {
            "Which H.264 decoder this computer uses to play the remote desktop. \
             Hover a choice for speed and trade-offs."
        } else {
            "Which H.264 encoder this computer uses when hosting. \
             Hover a choice for speed and trade-offs."
        });
    egui::ComboBox::from_id_salt(label.id)
        .selected_text(if value.is_empty() {
            "Automatic"
        } else {
            media::codec_name(value).unwrap_or(value.as_str())
        })
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .show_ui(ui, |ui| {
            if ui
                .selectable_label(value.is_empty(), "Automatic")
                .on_hover_text(&automatic)
                .clicked()
            {
                value.clear();
                ui.close();
            }
            for &candidate in candidates {
                let name = media::codec_name(candidate).unwrap_or(candidate);
                let tip = match media::codec_description(candidate) {
                    Some(desc) => format!("{desc}\n({candidate})"),
                    None => candidate.to_string(),
                };
                if ui
                    .selectable_label(value == candidate, name)
                    .on_hover_text(tip)
                    .clicked()
                {
                    *value = candidate.into();
                    ui.close();
                }
            }
            ui.separator();
            let edit = ui.label("Custom GStreamer element");
            let edit = ui
                .text_edit_singleline(value)
                .labelled_by(edit.id)
                .on_hover_text(format!(
                    "Type any GStreamer {kind} element name. Leave blank for Automatic."
                ));
            if edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                ui.close();
            }
        })
        .response
        .labelled_by(label.id)
        .on_hover_text(if value.is_empty() {
            automatic
        } else {
            match media::codec_description(value) {
                Some(desc) => format!("{desc}\n({value})"),
                None => value.clone(),
            }
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listed_includes_self_under_ready() {
        let ctx = egui::Context::default();
        let app = Gui::new(&eframe::CreationContext::_new_kittest(ctx)).unwrap();
        let me: Node = serde_json::from_value(serde_json::json!({
            "HostName": "room-pc",
            "OS": "linux",
            "Online": true,
            "TailscaleIPs": ["100.64.0.20"]
        }))
        .unwrap();
        let peer: Node = serde_json::from_value(serde_json::json!({
            "HostName": "rbn",
            "OS": "windows",
            "Online": true,
            "TailscaleIPs": ["100.64.0.21"]
        }))
        .unwrap();
        let net = Network {
            me: Some(me.clone()),
            error: None,
            shields_up: false,
            devices: vec![
                Device {
                    node: me,
                    app: AppState::Ready,
                    lan: None,
                    commit: None,
                    can_update: false,
                    displays: crate::proto::HostDisplays::default(),
                    choose_monitor: true,
                },
                Device {
                    node: peer,
                    app: AppState::Ready,
                    lan: None,
                    commit: None,
                    can_update: false,
                    displays: crate::proto::HostDisplays::default(),
                    choose_monitor: false,
                },
            ]
            .into(),
            refreshing: false,
            probe_port: Some(app.remote_port),
        };
        let groups = app.listed(&net, "");
        let ready = groups
            .iter()
            .find(|(title, _)| *title == "READY")
            .map(|(_, rows)| {
                rows.iter()
                    .map(|device| device.node.short_name())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        assert!(
            ready.contains(&"room-pc"),
            "self should appear under READY; got {ready:?}"
        );
        assert!(
            ready.contains(&"rbn"),
            "peers should still appear under READY; got {ready:?}"
        );
    }

    #[test]
    fn no_devices_yet_explains_tailscale_and_refresh() {
        let blank = || Network {
            me: None,
            error: None,
            shields_up: false,
            devices: Arc::default(),
            refreshing: false,
            probe_port: None,
        };
        assert_eq!(
            no_devices_yet(&blank()),
            "No other computers signed in to your tailnet yet."
        );
        assert_eq!(
            no_devices_yet(&Network {
                refreshing: true,
                ..blank()
            }),
            "Looking for devices…"
        );
        assert_eq!(
            no_devices_yet(&Network {
                error: Some("tailscaled is not running".into()),
                ..blank()
            }),
            "Devices appear here once Tailscale is connected."
        );
    }

    #[test]
    fn clear_device_filter_button_clears_query_and_focuses_search() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut app = Gui::new(&eframe::CreationContext::_new_kittest(ctx.clone())).unwrap();
        app.filter = "workshop".into();
        let net = Network {
            me: None,
            error: None,
            shields_up: false,
            devices: Arc::default(),
            refreshing: false,
            probe_port: None,
        };
        let mut render = |events| {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(292.0, 120.0))),
                    events,
                    ..Default::default()
                },
                |ui| app.search_field(ui, &net),
            );
            output.textures_delta.clear();
            output
        };
        let output = render(Vec::new());
        let (target, _) = output
            .platform_output
            .accesskit_update
            .unwrap()
            .nodes
            .into_iter()
            .find(|(_, node)| node.role() == Role::Button && node.label() == Some("Clear filter"))
            .expect("the active filter should expose a Clear filter button");
        render(vec![egui::Event::AccessKitActionRequest(
            egui::accesskit::ActionRequest {
                action: egui::accesskit::Action::Click,
                target_tree: egui::accesskit::TreeId::ROOT,
                target_node: target,
                data: None,
            },
        )]);

        assert!(app.filter.is_empty());
        assert!(ctx.memory(|memory| memory.has_focus(egui::Id::unique(FILTER))));
    }

    #[test]
    fn filter_shortcut_stays_inside_the_search_field() {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let mut app = Gui::new(&eframe::CreationContext::_new_kittest(ctx.clone())).unwrap();
        let net = Network {
            me: None,
            error: None,
            shields_up: false,
            devices: Arc::default(),
            refreshing: false,
            probe_port: None,
        };
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(292.0, 80.0))),
                ..Default::default()
            },
            |ui| app.search_field(ui, &net),
        );
        output.textures_delta.clear();
        let shortcut = if cfg!(target_os = "macos") {
            "⌘K"
        } else {
            "Ctrl K"
        };
        let mut field = None;
        let mut cap = None;
        let mut label = None;
        for shape in &output.shapes {
            match &shape.shape {
                egui::Shape::Rect(rect) if rect.corner_radius.nw == 8 => field = Some(rect.rect),
                egui::Shape::Rect(rect)
                    if rect.corner_radius.nw == 4 && (rect.rect.height() - 20.0).abs() < 1.0 =>
                {
                    cap = Some(rect.rect);
                }
                egui::Shape::Text(text) if text.galley.job.text == shortcut => {
                    label = Some(text.visual_bounding_rect());
                }
                _ => {}
            }
        }
        let field = field.expect("search field");
        let cap = cap.expect("shortcut key cap");
        let label = label.expect("shortcut label");
        let inside = |inner: Rect| {
            inner.left() >= field.left() - 0.5
                && inner.right() <= field.right() + 0.5
                && inner.top() >= field.top() - 0.5
                && inner.bottom() <= field.bottom() + 0.5
        };
        assert!(inside(cap), "key cap {cap:?} sticks out of {field:?}");
        assert!(
            inside(label),
            "shortcut text {label:?} sticks out of {field:?}"
        );
    }

    #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
    #[test]
    fn unregistered_matches_linux_and_windows_startup_status() {
        assert!(unregistered("Run cl config to register startup"));
        assert!(unregistered("Turn on Host at sign-in to register startup"));
        assert!(!unregistered("Enabled"));
        assert!(!unregistered("Off"));
    }

    #[test]
    fn headline_drops_error_causes() {
        assert_eq!(
            headline("update: could not check: could not check GitHub: fatal: no"),
            "update: could not check"
        );
        assert_eq!(
            headline("could not read the backups in /x: expected value"),
            "could not read the backups in /x"
        );
        assert_eq!(
            headline("room-pc: stream: 60 fps, round trip 4.0 ms"),
            "room-pc: stream: 60 fps, round trip 4.0 ms"
        );
        assert_eq!(
            headline("update: checking GitHub"),
            "update: checking GitHub"
        );
        assert_eq!(
            headline("Computer Link was updated. Click Restart"),
            "Computer Link was updated. Click Restart"
        );
    }

    #[test]
    fn host_transfer_row_shows_computers_file_destination_and_eta() {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let transfer = crate::transfer::ActiveTransfer {
            id: 1,
            direction: crate::transfer::Direction::Incoming,
            peer: "laptop".into(),
            file: "movie.mkv".into(),
            folder: "/home/me/Downloads".into(),
            done: 420 * 1024 * 1024,
            total: 1024 * 1024 * 1024,
            bytes_per_sec: 50 * 1024 * 1024,
            eta_secs: Some(12),
        };
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(760.0, 120.0))),
                ..Default::default()
            },
            |ui| {
                host_transfer_row(ui, &transfer, "desktop");
            },
        );
        output.textures_delta.clear();
        let texts: Vec<String> = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(t) => Some(t.galley.job.text.clone()),
                _ => None,
            })
            .collect();
        assert!(texts.iter().any(|t| t == "laptop"), "texts: {texts:?}");
        assert!(texts.iter().any(|t| t == "desktop"), "texts: {texts:?}");
        assert!(
            texts.iter().any(|t| t.contains("movie.mkv")),
            "texts: {texts:?}"
        );
        assert!(
            texts.iter().any(|t| t.contains("/home/me/Downloads")),
            "texts: {texts:?}"
        );
        assert!(
            texts.iter().any(|t| t == "about 12 s left"),
            "texts: {texts:?}"
        );
    }

    #[test]
    fn desktop_primary_prefers_show_then_take_over() {
        assert_eq!(
            desktop_primary(true, true, true),
            DesktopPrimary::Show,
            "own live session wins over busy"
        );
        assert_eq!(
            desktop_primary(true, false, true),
            DesktopPrimary::Connect,
            "own session without a window still connects"
        );
        assert_eq!(
            desktop_primary(false, false, true),
            DesktopPrimary::TakeOver
        );
        assert_eq!(
            desktop_primary(false, false, false),
            DesktopPrimary::Connect
        );
    }
}
