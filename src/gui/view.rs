//! The launcher window: device sidebar (devices, outgoing sessions and this
//! computer), the selected device's connection controls and screen (`screen`),
//! and the activity bar.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, CursorIcon, Layout, Margin, Rect, RichText, Role,
    Sense, Stroke, Ui, Vec2, WidgetInfo, pos2, vec2,
};

use super::widgets::{self, Button, Icon, Kind};
use super::{
    AppState, Device, Gui, LOCAL_NETWORK_LABEL, LoadWatch, Session, backups, hardware, screen,
    theme,
};
use crate::lan::Route;
use crate::load;
use crate::profile::{FpsPreference, Profile};
use crate::tailnet::{self, Node};
use crate::{hosting, media};

const RAIL_WIDTH: f32 = 256.0;
/// Narrower than this, the sidebar folds into the main column.
const SIDEBAR_FROM: f32 = 820.0;
/// Minimum central width for the screen and the hardware column to sit side by side.
const DASHBOARD_SPLIT_FROM: f32 = 700.0;
/// The hardware column's narrowest width.
const DASHBOARD_MIN_WIDTH: f32 = 264.0;
/// Width the hardware column opens at when the window has room.
const DASHBOARD_DEFAULT: f32 = 296.0;
/// Room the hardware column always leaves for the screen beside it.
const DASHBOARD_MIN_SCREEN: f32 = 420.0;
const GAP: f32 = 10.0;
const SESSION_ROW: f32 = 52.0;
/// Extra height when a narrow session row puts its buttons under the name.
const SESSION_BUTTONS: f32 = 36.0;
/// Below this width a session row uses the column layout. The device column
/// is 292 points, so its rows always do.
const SESSION_COLUMN_FROM: f32 = 420.0;
const TRANSFER_ROW: f32 = 66.0;
/// The device filter's id, so the list's arrow keys know when it has focus.
const FILTER: &str = "device_filter";
/// Whether `hosting::startup_status` says Host at sign-in is on but its
/// startup entry is missing, which turning the switch on fixes.
#[cfg(any(target_os = "linux", windows, target_os = "macos"))]
pub(super) fn unregistered(status: &str) -> bool {
    cfg!(any(target_os = "linux", target_os = "macos", windows))
        && matches!(
            status,
            "Run cl config to register startup" | "Turn on Host at sign-in to register startup"
        )
}
/// The session window's shortcuts, as keys and what they do.
const KEYS: [(&str, &str); 5] = [
    ("Ctrl+Alt+G", "mouse"),
    ("Ctrl+Alt+F", "fullscreen"),
    ("Ctrl+Alt+M", "mute"),
    ("Ctrl+Alt+S", "stats"),
    ("Ctrl+Alt+Q", "disconnect"),
];
const SHORTCUTS: &str = "In the session window: Ctrl+Alt+G captures or releases the mouse, \
                         Ctrl+Alt+F toggles fullscreen, Ctrl+Alt+M mutes, Ctrl+Alt+S toggles \
                         the stats HUD, Ctrl+Alt+K switches whether Alt+Tab goes to the other \
                         computer and Ctrl+Alt+Q disconnects";

/// Primary connection-card action for a selected desktop host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DesktopPrimary {
    Connect,
    Show,
    TakeOver,
}

fn desktop_primary(mine: bool, showable: bool, busy: bool) -> DesktopPrimary {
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
    pub(super) lan_pairings: Arc<HashMap<String, bool>>,
    pub(super) refreshing: bool,
    pub(super) probe_port: Option<u16>,
}

/// How a device's hosting state is shown: label, colour and background.
fn state_style(state: &AppState) -> (&'static str, Color32, Color32) {
    match state {
        AppState::Ready => ("Hosting · ready", theme::GREEN, theme::GREEN_SOFT),
        AppState::Busy => ("In a session", theme::AMBER, theme::AMBER_SOFT),
        AppState::Checking => ("Checking", theme::AMBER, theme::AMBER_SOFT),
        AppState::Refused(_) => ("Refused", theme::RED, theme::RED_SOFT),
        AppState::NotHosting => ("Not hosting", theme::MUTED, theme::RAISED),
        AppState::Offline => ("Offline", theme::FAINT, theme::RAISED),
    }
}

fn os_name(os: &str) -> &str {
    match os {
        "linux" => "Linux",
        "windows" => "Windows",
        "macos" | "macOS" | "darwin" => "macOS",
        other => other,
    }
}

fn device_icon(os: &str) -> Icon {
    if os.eq_ignore_ascii_case("macos") {
        Icon::Laptop
    } else {
        Icon::Monitor
    }
}

/// Keep the load stream while this target can take a desktop or file
/// connection. That includes Ready, Busy, and a manual address. An empty
/// selection does not.
fn watch_hardware(can_share: bool, target: &str) -> bool {
    can_share && !target.is_empty()
}

/// Short commit (or "Older version") and colors for a hosting device's build.
fn build_mark(device: &Device) -> Option<(String, Color32, String)> {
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
                "This computer runs {ours}. If a connection fails, check for updates on both \
                 computers and update them together."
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
fn build_label(ui: &mut Ui, device: &Device) {
    let Some((text, color, hover)) = build_mark(device) else {
        return;
    };
    // Same short commit as the device list. A "Runs …" prefix truncated the
    // hash away in the card subtitle next to the path.
    ui.add(egui::Label::new(RichText::new(text).color(color).monospace()).truncate())
        .on_hover_text(hover);
}

fn path_label(path: &tailnet::Path) -> (String, Color32) {
    match path {
        tailnet::Path::Direct(_) => ("Direct".into(), theme::FAINT),
        tailnet::Path::Relay(region) => (format!("Relay ({region})"), theme::AMBER),
        tailnet::Path::Unknown => ("No path yet".into(), theme::FAINT),
    }
}

/// Formats structured stream metrics as `(value, unit)` pairs.
fn stream_stats(stats: Option<super::StreamStats>) -> Vec<(String, &'static str)> {
    let Some(stats) = stats else {
        return Vec::new();
    };
    vec![
        (format!("{:.0}", stats.fps), "fps"),
        (format!("{:.1}", stats.mbit_per_sec), "Mbit/s"),
        (format!("{:.1}", stats.rtt_ms), "ms RTT"),
    ]
}

/// An error's outermost message without the causes `{:#}` appends, such as
/// `update: could not check` for `update: could not check: could not check
/// GitHub: fatal: …`. Other lines are kept whole, since a session's status
/// can contain `: ` too. The full text stays in the activity log.
fn headline(line: &str) -> &str {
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

/// A line of muted text inside a card.
fn note(ui: &mut Ui, text: &str) {
    egui::Frame::new()
        .inner_margin(Margin::symmetric(14, 12))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.add(egui::Label::new(RichText::new(text).color(theme::MUTED)).wrap());
        });
}

/// Why the device list or the narrow Device menu is empty.
fn no_devices_yet(net: &Network) -> &'static str {
    if net.error.is_some() {
        "Devices appear here once Tailscale is connected."
    } else if net.refreshing {
        "Looking for devices…"
    } else {
        "No other computers signed in to your tailnet yet."
    }
}

impl Gui {
    pub(super) fn show(&mut self, ui: &mut Ui, _frame: &eframe::Frame) {
        #[cfg(target_os = "linux")]
        let launcher_xid = {
            use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
            _frame
                .window_handle()
                .ok()
                .and_then(|handle| match handle.as_raw() {
                    RawWindowHandle::Xlib(handle) => handle.window.try_into().ok(),
                    RawWindowHandle::Xcb(handle) => Some(handle.window.get()),
                    _ => None,
                })
        };
        #[cfg(not(target_os = "linux"))]
        let launcher_xid = None;
        self.show_with_xid(ui, launcher_xid);
    }

    fn show_with_xid(&mut self, ui: &mut Ui, launcher_xid: Option<u32>) {
        let ctx = ui.ctx().clone();
        let net = {
            let t = self.tailnet.lock().unwrap();
            Network {
                me: t.me.clone(),
                error: t.error.clone(),
                shields_up: t.shields_up,
                devices: t.devices.clone(),
                lan_pairings: t.lan_pairings.clone(),
                refreshing: t.refreshing,
                probe_port: t.port,
            }
        };

        self.poll_folder_sync(&ctx);
        self.poll_remote_hosting(&ctx);
        self.poll_end_session(&ctx);
        self.poll_lan_pair(&ctx);
        self.poll_activity(&ctx);
        self.poll_fan_control(&ctx);
        self.header(ui, &net);
        self.top_banners(ui);
        self.terminal.poll_hidden(ui);
        self.activity_bar(ui);

        // Start on another computer that can be connected to, once one is known.
        if self.selection.device.is_empty() {
            let checking = net.devices.iter().any(|d| d.app == AppState::Checking);
            let first = net
                .devices
                .iter()
                .find(|d| !d.node.is_self && d.app == AppState::Ready)
                .or_else(|| {
                    net.devices
                        .iter()
                        .find(|d| !d.node.is_self)
                        .filter(|_| !checking)
                });
            if let Some(first) = first {
                self.select_device(first.node.short_name(), false);
            }
        }

        let me = net
            .me
            .as_ref()
            .map(|m| m.short_name())
            .unwrap_or("This computer");
        let host_transfers = self.active_host_transfers();

        let wide = ui.available_width() >= SIDEBAR_FROM;
        if self.settings_open {
            egui::CentralPanel::default()
                .frame(
                    egui::Frame::new()
                        .fill(theme::BG)
                        .inner_margin(Margin::symmetric(18, 14)),
                )
                .show(ui, |ui| {
                    self.show_settings_page(ui, &net);
                });
        } else {
            if wide {
                self.sidebar(ui, &net, launcher_xid);
            }
            egui::CentralPanel::default()
                .frame(
                    egui::Frame::new()
                        .fill(theme::BG)
                        .inner_margin(Margin::symmetric(14, 12)),
                )
                .show(ui, |ui| {
                    if self.two_pane.is_some() {
                        self.show_two_pane(ui, me);
                        return;
                    }
                    let width = ui.available_width();
                    let target = self.selection.device.clone();
                    let manual = self.manual_target && !target.is_empty();
                    let device = net
                        .devices
                        .iter()
                        .find(|d| !manual && d.node.short_name() == target);
                    let state = device.map(|d| d.state(self.remote_port, net.probe_port));
                    let can_share = manual
                        || (net.probe_port == Some(self.remote_port)
                            && matches!(state, Some(AppState::Ready | AppState::Busy)));
                    let show_hardware = wide && width >= DASHBOARD_SPLIT_FROM;
                    let (minimized, unfocused) = ui.ctx().input(|i| {
                        (
                            i.viewport().minimized.unwrap_or(false),
                            i.viewport().focused == Some(false),
                        )
                    });
                    let streaming_now = self
                        .sessions
                        .iter_mut()
                        .any(|s| s.is_desktop() && s.proc.running());
                    let watched = show_hardware
                        && !minimized
                        && !(unfocused && streaming_now)
                        && watch_hardware(can_share, &target);
                    let snapshot = self.follow_load(ui.ctx(), watched.then_some(target.as_str()));
                    // Ready/Busy/Checking should not claim "isn't hosting" while the
                    // first hardware reading is still in flight.
                    let expecting_hardware = !target.is_empty()
                        && matches!(
                            state,
                            Some(AppState::Ready | AppState::Busy | AppState::Checking)
                        );
                    // Only beside the sidebar: a folded window's full width would
                    // otherwise squeeze the screen between 700 and 820.
                    if show_hardware {
                        let widest = (width - DASHBOARD_MIN_SCREEN - GAP)
                            .min(width * 0.45)
                            .max(DASHBOARD_MIN_WIDTH);
                        egui::Panel::right("hardware_dashboard")
                            .resizable(widest > DASHBOARD_MIN_WIDTH + 8.0)
                            .default_size(DASHBOARD_DEFAULT.min(widest))
                            .size_range(DASHBOARD_MIN_WIDTH..=widest)
                            .frame(egui::Frame::new().outer_margin(Margin {
                                left: GAP as i8,
                                ..Margin::ZERO
                            }))
                            .show(ui, |ui| {
                                ui.set_clip_rect(ui.max_rect().intersect(ui.clip_rect()));
                                let controls = self.activity_stop.controls(&target);
                                let mut fan_controls = self.fan_control.controls(&target);
                                if let Some(event) = hardware::show_snapshot(
                                    ui,
                                    &target,
                                    snapshot.as_deref(),
                                    expecting_hardware,
                                    &controls,
                                    &mut fan_controls,
                                ) {
                                    match event {
                                        hardware::HardwareEvent::Activity(ev) => {
                                            self.on_activity(&ctx, &target, ev);
                                        }
                                        hardware::HardwareEvent::Fan {
                                            ids,
                                            target: fan_target,
                                        } => {
                                            self.on_fan_control(&ctx, &target, ids, fan_target);
                                        }
                                    }
                                }
                            });
                    }
                    let workspace_rect = ui.available_rect_before_wrap();
                    let mut workspace_ui = ui.new_child(
                        egui::UiBuilder::new()
                            .max_rect(workspace_rect)
                            .layout(Layout::top_down(Align::Min)),
                    );
                    workspace_ui.set_clip_rect(workspace_rect.intersect(workspace_ui.clip_rect()));
                    if self.terminal.open {
                        let target = if self.this_computer_selected() {
                            let name = if me.is_empty() {
                                "This computer".to_owned()
                            } else {
                                me.to_owned()
                            };
                            Some(super::terminal::Target {
                                name,
                                kind: super::terminal::TargetKind::Local,
                            })
                        } else if self.manual_target && !self.selection.device.is_empty() {
                            let name = self.selection.device.clone();
                            let ssh_ip = name.parse::<std::net::IpAddr>().ok();
                            Some(super::terminal::Target {
                                name: name.clone(),
                                kind: super::terminal::TargetKind::Remote {
                                    device: name,
                                    port: self.remote_port,
                                    route: self.route,
                                    ssh_ip,
                                },
                            })
                        } else {
                            net.devices
                                .iter()
                                .find(|d| d.node.short_name() == self.selection.device)
                                .and_then(|d| {
                                    if d.node.is_self {
                                        Some(super::terminal::Target {
                                            name: d.node.short_name().to_owned(),
                                            kind: super::terminal::TargetKind::Local,
                                        })
                                    } else if super::terminal::can_open(d) {
                                        let name = d.node.short_name().to_owned();
                                        let ssh_ip = d
                                            .node
                                            .online
                                            .then(|| super::terminal::terminal_ip(&d.node))
                                            .flatten();
                                        Some(super::terminal::Target {
                                            name: name.clone(),
                                            kind: super::terminal::TargetKind::Remote {
                                                device: name,
                                                port: self.remote_port,
                                                route: self.route,
                                                ssh_ip,
                                            },
                                        })
                                    } else {
                                        None
                                    }
                                })
                        };
                        self.terminal
                            .show(&mut workspace_ui, self.rt.handle(), target);
                        return;
                    }
                    egui::ScrollArea::vertical()
                        .id_salt("workspace")
                        .max_width(workspace_rect.width())
                        .auto_shrink(false)
                        .show(&mut workspace_ui, |ui| {
                            ui.set_max_width(ui.available_width());
                            self.workspace(ui, &net, me, &host_transfers, wide, launcher_xid)
                        });
                });
        }

        self.setup_window(&ctx);
        if self.tailscale.show(self.rt.handle(), &ctx) {
            self.refresh(ctx.clone(), true);
        }
        #[cfg(any(target_os = "linux", windows))]
        self.internet_sharing.show(&ctx);
        self.power_window(&ctx);
        self.updates_dialog(&ctx);
        self.phone_window(&ctx, net.me.as_ref());
        if self.folder_sync.popup_open {
            self.show_sync_dialog(&ctx, me);
        }
        self.remote_folder_picker_window(&ctx);
        let drop_target = self.selection.device.clone();
        let drop_manual = self.manual_target && !drop_target.is_empty();
        let drop_local = self.this_computer_selected();
        let drop_device = net
            .devices
            .iter()
            .find(|d| !drop_manual && d.node.short_name() == drop_target);
        let drop_state = drop_device.map(|d| d.state(self.remote_port, net.probe_port));
        let can_share_drop = !drop_target.is_empty()
            && !drop_local
            && (drop_manual
                || (net.probe_port == Some(self.remote_port)
                    && matches!(drop_state, Some(AppState::Ready | AppState::Busy))));
        if !self.settings_open
            && self.two_pane.is_none()
            && !self.is_transfers_tab_active()
            && !self.terminal.open
            && !self.has_open_modal()
            && can_share_drop
        {
            self.take_dropped_files(&ctx);
            if self.two_pane.is_none() {
                self.paint_os_drop_overlay(&ctx);
            }
        }
    }

    pub(super) fn header(&mut self, ui: &mut Ui, net: &Network) {
        egui::Panel::top("header")
            .exact_size(48.0)
            .frame(
                egui::Frame::new()
                    .fill(theme::RAIL)
                    .inner_margin(Margin::symmetric(16, 0)),
            )
            .show(ui, |ui| {
                let width = ui.available_width();
                let roomy = width >= 760.0;
                ui.horizontal_centered(|ui| {
                    widgets::tile(ui, Icon::Monitor, 26.0, theme::ACCENT, theme::ACCENT_INK);
                    if width >= 620.0 {
                        ui.label(RichText::new("Computer Link").font(theme::semibold(14.0)));
                    }
                    if roomy {
                        ui.label(RichText::new(crate::update::version_label()).color(theme::FAINT))
                            .on_hover_text(crate::update::commit().map_or_else(
                                || {
                                    "This build doesn't know which git commit it came from"
                                        .to_owned()
                                },
                                |commit| format!("Built from commit {commit}"),
                            ));
                    }
                    // Only the launcher can restart itself onto a new version.
                    if self.launcher.is_some() {
                        self.update_control(ui);
                    }
                    if self.two_pane.is_none()
                        && let Some((label, tip)) = self.folder_sync.running_pill()
                        && widgets::pill_button(ui, &label, theme::ACCENT, theme::ACCENT_SOFT)
                            .on_hover_text(tip)
                            .clicked()
                    {
                        self.folder_sync.popup_open = true;
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let settings_kind = if self.settings_open {
                            Kind::Primary
                        } else {
                            Kind::Normal
                        };
                        let settings = Button::new("Settings")
                            .icon(Icon::Gear)
                            .kind(settings_kind)
                            .height(28.0);
                        if ui
                            .add(settings)
                            .on_hover_text(if self.settings_open {
                                "Close Settings (Esc)"
                            } else {
                                "Open Settings"
                            })
                            .clicked()
                        {
                            self.settings_open = !self.settings_open;
                        }
                        // Narrower, the link chips' rates need the room.
                        let refresh = if width >= 1000.0 {
                            Button::new("Refresh").icon(Icon::Refresh).kind(Kind::Ghost)
                        } else {
                            Button::icon_only(Icon::Refresh, "Refresh")
                        };
                        if ui
                            .add_enabled(!net.refreshing, refresh)
                            .on_hover_text("Look for devices again")
                            .on_disabled_hover_text("Looking for devices…")
                            .clicked()
                        {
                            self.refresh(ui.ctx().clone(), true);
                        }
                        if net.refreshing {
                            ui.add(widgets::Spinner::default());
                        }
                        if let Some(err) = &net.error {
                            let label =
                                if err.contains("not signed in") || err.contains("NeedsLogin") {
                                    "Sign in"
                                } else {
                                    "Connect Tailscale"
                                };
                            if ui
                                .add(Button::new(label).kind(Kind::Primary).height(26.0))
                                .on_hover_text("Open Tailscale sign-in and connection controls")
                                .clicked()
                            {
                                self.tailscale.open(self.rt.handle(), ui.ctx());
                            }
                        }
                        if tailscale_chip(ui, net, width) {
                            self.tailscale.open(self.rt.handle(), ui.ctx());
                        }
                    });
                });
            });
    }

    fn top_banners(&mut self, ui: &mut Ui) {
        let show_pending =
            self.settings.require_device_approval && !self.trust_store.pending.is_empty();
        let show_welcome = self.show_first_launch_banner && !self.settings_open;
        if !show_pending && !show_welcome {
            return;
        }
        if show_pending {
            let count = self.trust_store.pending.len();
            let names: String = self
                .trust_store
                .pending
                .iter()
                .take(3)
                .map(|p| p.device_name.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            let label = if count == 1 {
                format!("Device waiting for approval: {names}")
            } else {
                format!("{count} devices waiting for approval: {names}")
            };
            egui::Panel::top("pending_approval_banner")
                .frame(
                    egui::Frame::new()
                        .fill(theme::PANEL)
                        .stroke(Stroke::new(1.0, theme::AMBER))
                        .inner_margin(Margin::symmetric(12, 6)),
                )
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        widgets::dot(ui, theme::AMBER);
                        ui.label(RichText::new(label).small().font(theme::semibold(12.5)));
                        if ui
                            .add(
                                Button::new("Review in Settings")
                                    .kind(Kind::Primary)
                                    .height(24.0),
                            )
                            .clicked()
                        {
                            self.settings_open = true;
                            self.settings_section = super::settings_page::SettingsSection::Hosting;
                        }
                    });
                });
        }
        if show_welcome {
            egui::Panel::top("first_launch_banner")
                .frame(
                    egui::Frame::new()
                        .fill(theme::PANEL)
                        .stroke(Stroke::new(1.0, theme::LINE))
                        .inner_margin(Margin::symmetric(12, 6)),
                )
                .show(ui, |ui| {
                    ui.horizontal_wrapped(|ui| {
                        ui.label(
                            RichText::new(
                                "Nothing was installed or started in the background. Hosting, \
                                 sign-in autostart, clipboard sync, phone power, and automatic \
                                 updates are off by default.",
                            )
                            .small()
                            .color(theme::MUTED),
                        );
                        if ui
                            .add(Button::new("Run setup…").kind(Kind::Primary).height(24.0))
                            .clicked()
                        {
                            self.open_setup(ui.ctx());
                        }
                        if ui
                            .add(Button::new("Settings").kind(Kind::Normal).height(24.0))
                            .clicked()
                        {
                            self.settings_open = true;
                            self.settings_section = super::settings_page::SettingsSection::Hosting;
                        }
                        if ui
                            .add(Button::new("Dismiss").kind(Kind::Ghost).height(24.0))
                            .clicked()
                        {
                            self.show_first_launch_banner = false;
                            self.first_launch_dismissed = true;
                        }
                    });
                });
        }
    }

    fn activity_bar(&mut self, ui: &mut Ui) {
        egui::Panel::bottom("activity")
            .frame(
                egui::Frame::new()
                    .fill(theme::RAIL)
                    .inner_margin(Margin::symmetric(10, 3)),
            )
            .show(ui, |ui| {
                // Keep the toggle row above the expandable log drawer so
                // expanding the log never clips the Activity button or Debug
                // logs checkbox off the bottom of the window.
                let width = ui.available_width();
                ui.allocate_ui_with_layout(
                    vec2(width, 26.0),
                    Layout::right_to_left(Align::Center),
                    |ui| {
                        // At the min window width the long label crowds the headline.
                        let debug_label = if width < SIDEBAR_FROM {
                            "Debug logs"
                        } else {
                            "Debug logs for new sessions"
                        };
                        ui.checkbox(
                            &mut self.debug_logs,
                            RichText::new(debug_label).small().color(theme::MUTED),
                        )
                        .on_hover_text("Write verbose logs for sessions started from this window");
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            let chevron = if self.show_log {
                                Icon::ChevronDown
                            } else {
                                Icon::ChevronUp
                            };
                            let toggle = Button::new("Activity")
                                .icon(chevron)
                                .kind(Kind::Ghost)
                                .height(24.0);
                            if ui.add(toggle).clicked() {
                                self.show_log = !self.show_log;
                            }
                            if let Some(notice) = self.notice.clone() {
                                let dismiss =
                                    Button::icon_only(Icon::Close, "Dismiss").height(24.0);
                                if ui.add(dismiss).clicked() {
                                    self.notice = None;
                                }
                                if ui
                                    .add(Button::new("Copy").kind(Kind::Ghost).height(24.0))
                                    .on_hover_text("Copy the full message")
                                    .clicked()
                                {
                                    ui.ctx().copy_text(notice.clone());
                                }
                                let text = RichText::new(headline(&notice)).color(theme::RED);
                                if ui
                                    .add(egui::Label::new(text).truncate().sense(Sense::click()))
                                    .on_hover_text(format!(
                                        "{notice}\n\nClick to toggle Activity log"
                                    ))
                                    .clicked()
                                {
                                    self.show_log = !self.show_log;
                                }
                            } else if let Some(last) = self.log.lock().unwrap().back() {
                                let text = RichText::new(headline(last))
                                    .font(theme::mono(11.5))
                                    .color(theme::FAINT);
                                ui.add(egui::Label::new(text).truncate())
                                    .on_hover_text(last);
                            }
                        });
                    },
                );
                if self.show_log {
                    widgets::rule(ui);
                    egui::ScrollArea::vertical()
                        .id_salt("log")
                        .max_height(160.0)
                        .auto_shrink([false, true])
                        .stick_to_bottom(true)
                        .show(ui, |ui| {
                            for line in self.log.lock().unwrap().iter() {
                                ui.label(RichText::new(line).monospace().color(theme::MUTED));
                            }
                        });
                }
            });
    }

    fn take_dropped_files(&mut self, ctx: &egui::Context) {
        let paths: Vec<std::path::PathBuf> = ctx
            .input(|i| i.raw.dropped_files.clone())
            .into_iter()
            .map(|f| f.path().to_path_buf())
            .collect();
        if paths.is_empty() || self.selection.device.is_empty() {
            return;
        }
        let target = self.selection.device.clone();
        let dest = self.send_folder_for(&target).map(str::to_owned);
        let on_transfers = self.screen_mode_for(&target) == screen::ScreenMode::Transfers;
        if !on_transfers {
            self.open_two_pane(ctx, target.clone());
        }
        // Keep existing files with numbered copies; only explicit two-pane
        // drops replace files in a browsed remote folder.
        self.send_paths(ctx, target.clone(), target, paths, dest);
    }

    fn paint_os_drop_overlay(&self, ctx: &egui::Context) {
        let hovered_count = ctx.input(|i| i.raw.hovered_files.len());
        if hovered_count == 0 || self.selection.device.is_empty() {
            return;
        }
        let target = &self.selection.device;
        let dest = self
            .send_folder_for(target)
            .unwrap_or("received-files folder");
        let title = if hovered_count == 1 {
            format!("Drop file to send to {target}")
        } else {
            format!("Drop {hovered_count} files to send to {target}")
        };
        let subtitle = format!("Destination: {dest}");

        let screen = ctx.content_rect();
        let layer_id = egui::LayerId::new(
            egui::Order::Foreground,
            egui::Id::unique("os_file_drop_overlay"),
        );
        let painter = ctx.layer_painter(layer_id);
        painter.rect_filled(screen, CornerRadius::ZERO, theme::SCRIM);

        let card_w = 360.0_f32.min((screen.width() - 32.0).max(200.0));
        let card_h = 112.0;
        let card = Rect::from_center_size(screen.center(), vec2(card_w, card_h));
        painter.rect(
            card,
            CornerRadius::same(12),
            theme::PANEL,
            Stroke::new(2.0, theme::ACCENT),
            egui::StrokeKind::Inside,
        );
        let icon_rect =
            Rect::from_center_size(pos2(card.center().x, card.top() + 30.0), Vec2::splat(24.0));
        widgets::paint_icon(&painter, icon_rect, Icon::Upload, theme::ACCENT);
        widgets::text(
            &painter,
            pos2(card.center().x, card.top() + 62.0),
            Align2::CENTER_CENTER,
            title,
            theme::semibold(14.0),
            theme::TEXT,
            card_w - 28.0,
        );
        widgets::text(
            &painter,
            pos2(card.center().x, card.top() + 86.0),
            Align2::CENTER_CENTER,
            subtitle,
            theme::regular(12.0),
            theme::MUTED,
            card_w - 28.0,
        );
    }

    fn sidebar(&mut self, ui: &mut Ui, net: &Network, launcher_xid: Option<u32>) {
        egui::Panel::left("devices")
            .exact_size(RAIL_WIDTH)
            .resizable(false)
            .frame(egui::Frame::new().fill(theme::RAIL))
            .show(ui, |ui| {
                egui::Panel::top("device_search")
                    .show_separator_line(false)
                    .frame(egui::Frame::new().inner_margin(Margin {
                        left: 12,
                        right: 12,
                        top: 12,
                        bottom: 2,
                    }))
                    .show(ui, |ui| self.search_field(ui, net));
                // A short window scrolls this computer along with the devices.
                let pinned = ui.available_height() >= 480.0;
                if pinned {
                    egui::Panel::bottom("local_host")
                        .show_separator_line(false)
                        .frame(egui::Frame::new().inner_margin(12.0))
                        .show(ui, |ui| self.local_controls(ui));
                }
                egui::CentralPanel::default()
                    .frame(egui::Frame::new().inner_margin(Margin::symmetric(8, 0)))
                    .show(ui, |ui| self.sidebar_body(ui, net, pinned, launcher_xid));
            });
    }

    /// Devices, then outgoing sessions in the gap above this computer.
    ///
    /// Sessions used to sit under the screen, which fills the workspace, so
    /// they only appeared once that view was scrolled. The column already
    /// has this gap when only a few computers are listed.
    fn sidebar_body(
        &mut self,
        ui: &mut Ui,
        net: &Network,
        pinned: bool,
        launcher_xid: Option<u32>,
    ) {
        let sessions = self.sessions.iter().any(|session| !session.is_transfer());
        if !pinned || !sessions {
            egui::ScrollArea::vertical()
                .id_salt("device_list")
                .auto_shrink(false)
                .show(ui, |ui| {
                    self.device_list(ui, net);
                    if sessions {
                        ui.add_space(8.0);
                        self.sessions_card(ui, launcher_xid, true);
                    }
                    if !pinned {
                        ui.add_space(12.0);
                        self.local_controls(ui);
                    }
                });
            return;
        }

        // Keep a few device rows on screen, and give the rest of the gap to
        // the sessions. Each list scrolls on its own.
        let available = ui.available_height();
        let wanted = self.sidebar_sessions_height();
        let min_list = 96.0;
        let gap = 8.0;
        let reserve = wanted.min((available - min_list - gap).max(72.0));
        let list_max = (available - reserve - gap).max(min_list);
        egui::ScrollArea::vertical()
            .id_salt("device_list")
            .auto_shrink([false, true])
            .max_height(list_max)
            .show(ui, |ui| self.device_list(ui, net));
        ui.add_space(gap);
        egui::ScrollArea::vertical()
            .id_salt("sidebar_sessions")
            .auto_shrink([false, true])
            .max_height(ui.available_height().max(0.0))
            .show(ui, |ui| self.sessions_card(ui, launcher_xid, true));
    }

    /// Height of the sessions card in the device column, so the device list
    /// can leave that room instead of pushing the card below the fold.
    fn sidebar_sessions_height(&self) -> f32 {
        let mut height = 44.0;
        let mut count = 0usize;
        for session in &self.sessions {
            if session.is_transfer() {
                continue;
            }
            if count > 0 {
                height += 1.0;
            }
            count += 1;
            height += sidebar_row_height(session);
        }
        height
    }

    /// The address field and this computer's hosting controls.
    fn local_controls(&mut self, ui: &mut Ui) {
        ui.spacing_mut().item_spacing.y = 6.0;
        self.manual_address(ui);
        ui.add_space(4.0);
        self.host_card(ui);
    }

    fn search_field(&mut self, ui: &mut Ui, net: &Network) {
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
    fn listed<'a>(&self, net: &'a Network, query: &str) -> Vec<(&'static str, Vec<&'a Device>)> {
        let query = query.trim().to_lowercase();
        const TITLES: [&str; 6] = [
            "READY",
            "IN A SESSION",
            "CHECKING",
            "NOT HOSTING",
            "REFUSED",
            "OFFLINE",
        ];
        let mut buckets: [Vec<&'a Device>; 6] = Default::default();
        for d in net.devices.iter() {
            if !query.is_empty() {
                let matches = d.node.dns().to_lowercase().contains(&query)
                    || d.node.short_name().to_lowercase().contains(&query)
                    || d.node
                        .tailscale_ips
                        .iter()
                        .any(|ip| ip.to_string().contains(&query));
                if !matches {
                    continue;
                }
            }
            let idx = match d.state(self.remote_port, net.probe_port) {
                AppState::Ready => 0,
                AppState::Busy => 1,
                AppState::Checking => 2,
                AppState::NotHosting => 3,
                AppState::Refused(_) => 4,
                AppState::Offline => 5,
            };
            buckets[idx].push(d);
        }
        TITLES
            .into_iter()
            .zip(buckets)
            .filter(|(_, rows)| !rows.is_empty())
            .collect()
    }

    /// Up and Down move the selection through the list while nothing else
    /// is typed into. Enter in the filter selects the first match, or
    /// connects to the selected device once it is selected and ready.
    fn list_keys(&mut self, ui: &mut Ui, net: &Network, filter_enter: bool) {
        let (down, up) = if filter_enter {
            (false, false)
        } else {
            let focus = ui.memory(|m| m.focused());
            if focus.is_some() && focus != Some(egui::Id::unique(FILTER)) {
                return;
            }
            // The arrows belong to an open dialog or dropdown, not the list behind it.
            if ui.memory(|m| m.top_modal_layer().is_some()) || egui::Popup::is_any_open(ui.ctx()) {
                return;
            }
            let keys = ui.input(|i| {
                (
                    i.key_pressed(egui::Key::ArrowDown),
                    i.key_pressed(egui::Key::ArrowUp),
                )
            });
            if !keys.0 && !keys.1 {
                return;
            }
            keys
        };
        let order: Vec<&Device> = self
            .listed(net, &self.filter)
            .into_iter()
            .flat_map(|(_, rows)| rows)
            .collect();
        if order.is_empty() {
            return;
        }
        let at = order
            .iter()
            .position(|d| !self.manual_target && d.node.short_name() == self.selection.device);
        if filter_enter {
            match at.map(|i| order[i]) {
                Some(d) if *d.state(self.remote_port, net.probe_port) == AppState::Ready => {
                    let name = d.node.short_name().to_owned();
                    // This machine appears under READY; don't open a self-session.
                    if self.is_local_topology_target(&name) {
                        self.select_device(&name, false);
                    } else {
                        self.connect(ui.ctx(), name.clone(), name);
                    }
                }
                Some(_) => {}
                None => self.select_device(order[0].node.short_name(), false),
            }
            return;
        }
        let next = match (at, down, up) {
            (None, true, _) | (None, _, true) => Some(0),
            (Some(i), true, _) => Some((i + 1).min(order.len() - 1)),
            (Some(i), _, true) => Some(i.saturating_sub(1)),
            _ => None,
        };
        if let Some(next) = next
            && Some(next) != at
        {
            self.select_device(order[next].node.short_name(), false);
        }
    }

    /// The narrow window's device switcher: every listed device with its
    /// state, in the sidebar's order.
    fn device_menu(&mut self, ui: &mut Ui, net: &Network) {
        let groups = self.listed(net, &self.filter);
        let selected_device = (!self.manual_target)
            .then_some(self.selection.device.as_str())
            .filter(|name| !name.is_empty())
            .and_then(|name| net.devices.iter().find(|d| d.node.short_name() == name));
        let current = {
            let mut job = egui::text::LayoutJob::default();
            let strong = |color| egui::TextFormat::simple(theme::semibold(13.0), color);
            let regular = |color| egui::TextFormat::simple(theme::regular(13.0), color);
            if self.selection.device.is_empty() {
                job.append("Select a device", 0.0, strong(theme::TEXT));
            } else if let Some(device) = selected_device {
                let name = device.node.short_name();
                let (label, color, _) = state_style(device.state(self.remote_port, net.probe_port));
                job.append(name, 0.0, strong(theme::TEXT));
                job.append(&format!("  {label}"), 0.0, regular(color));
            } else {
                job.append(&self.selection.device, 0.0, strong(theme::TEXT));
                if self.manual_target {
                    job.append("  Manual address", 0.0, regular(theme::MUTED));
                }
            }
            job
        };
        let mut chosen = None;
        ui.horizontal(|ui| {
            let device_label = ui.label(RichText::new("Device").color(theme::MUTED));
            egui::ComboBox::from_id_salt("device_menu")
                .selected_text(current)
                .width((ui.available_width() - 8.0).min(360.0))
                .show_ui(ui, |ui| {
                    if groups.is_empty() {
                        let text = if !self.filter.trim().is_empty() {
                            "No matching devices."
                        } else {
                            no_devices_yet(net)
                        };
                        ui.label(RichText::new(text).color(theme::FAINT));
                    }
                    for (title, rows) in &groups {
                        // Match the sidebar's state groups so a long menu stays scannable.
                        ui.label(
                            RichText::new(*title)
                                .font(theme::semibold(11.0))
                                .color(theme::FAINT),
                        );
                        for device in rows {
                            let name = device.node.short_name();
                            let (label, color, _) =
                                state_style(device.state(self.remote_port, net.probe_port));
                            let selected = !self.manual_target && self.selection.device == name;
                            let mut job = egui::text::LayoutJob::default();
                            let format =
                                |color| egui::TextFormat::simple(theme::regular(13.0), color);
                            job.append(name, 0.0, format(theme::TEXT));
                            job.append(&format!("  {label}"), 0.0, format(color));
                            if ui.selectable_label(selected, job).clicked() {
                                chosen = Some(name.to_owned());
                            }
                        }
                    }
                })
                .response
                .labelled_by(device_label.id);
        });
        if let Some(name) = chosen {
            self.select_device(&name, false);
        }
    }

    fn device_list(&mut self, ui: &mut Ui, net: &Network) {
        ui.spacing_mut().item_spacing.y = 2.0;
        let query = self.filter.trim().to_lowercase();
        let groups = self.listed(net, &self.filter);
        let any = !groups.is_empty();
        for (title, rows) in groups {
            let (rect, _) = widgets::row(ui, 28.0, Sense::hover());
            let font = theme::semibold(11.0);
            ui.painter().text(
                rect.left_bottom() + vec2(8.0, -4.0),
                Align2::LEFT_BOTTOM,
                title,
                font.clone(),
                theme::FAINT,
            );
            ui.painter().text(
                rect.right_bottom() + vec2(-8.0, -4.0),
                Align2::RIGHT_BOTTOM,
                rows.len().to_string(),
                font,
                theme::FAINT,
            );
            for device in rows {
                self.device_row(ui, device, net.probe_port);
            }
        }
        if !any {
            let text = if !query.is_empty() {
                "No matching devices."
            } else {
                no_devices_yet(net)
            };
            note(ui, text);
        }
    }

    fn device_row(&mut self, ui: &mut Ui, device: &Device, probe_port: Option<u16>) {
        let node = &device.node;
        let name = node.short_name();
        let state = device.state(self.remote_port, probe_port);
        let selected = !self.manual_target && self.selection.device == name;
        let mine = self
            .sessions
            .iter_mut()
            .any(|s| s.is_desktop() && s.device == name && s.proc.running());
        let (label, color, _) = state_style(state);
        let update_addr = if device.can_update
            && node.online
            && device.lan.is_none()
            && matches!(state, AppState::Ready | AppState::Busy)
        {
            node.ipv4().map(|ip| SocketAddr::new(ip, self.remote_port))
        } else {
            None
        };

        let (rect, response) = widgets::row(ui, 42.0, Sense::click());
        let update_size = 26.0;
        let update_right = rect.right() - if mine { 44.0 } else { 24.0 };
        let update_rect = Rect::from_center_size(
            pos2(update_right - update_size / 2.0, rect.center().y),
            Vec2::splat(update_size),
        );
        response.widget_info(|| {
            WidgetInfo::selected(
                Role::ListBoxOption,
                true,
                selected,
                format!("{name}, {label}"),
            )
        });
        let painter = ui.painter();
        if selected || response.hovered() || response.has_focus() {
            let fill = if selected {
                theme::ACCENT_SOFT
            } else {
                theme::RAISED
            };
            painter.rect_filled(rect, CornerRadius::same(8), fill);
        }
        if response.has_focus() {
            painter.rect_stroke(
                rect,
                CornerRadius::same(8),
                Stroke::new(2.0, theme::ACCENT),
                egui::StrokeKind::Inside,
            );
        }
        if selected {
            let bar = Rect::from_min_size(rect.left_top() + vec2(0.0, 9.0), vec2(3.0, 24.0));
            painter.rect_filled(bar, CornerRadius::same(2), theme::ACCENT);
        }
        let offline = matches!(state, AppState::Offline);
        let (fill, ink) = if selected {
            (theme::LINE_STRONG, theme::ACCENT)
        } else if offline {
            (theme::RAIL, theme::FAINT)
        } else {
            (theme::RAISED, theme::MUTED)
        };
        let square = Rect::from_min_size(rect.left_top() + vec2(8.0, 7.0), Vec2::splat(28.0));
        widgets::paint_tile(painter, square, device_icon(&node.os), fill, ink);

        let x = square.right() + 9.0;
        let text_right = if update_addr.is_some() {
            update_rect.left() - 4.0
        } else {
            rect.right() - 44.0
        };
        let width = text_right - x;
        let display_name = if node.is_self {
            format!("{name} · This computer")
        } else {
            name.to_owned()
        };
        widgets::text(
            painter,
            pos2(x, rect.center().y - 8.0),
            Align2::LEFT_CENTER,
            &display_name,
            theme::semibold(13.0),
            if offline { theme::MUTED } else { theme::TEXT },
            width,
        );
        let os = os_name(&node.os);
        let detail_pos = pos2(x, rect.center().y + 9.0);
        let build = build_mark(device);
        let detail_end = if let Some(route) = device.lan {
            let drawn = widgets::text(
                painter,
                detail_pos,
                Align2::LEFT_CENTER,
                format!("{os} · "),
                theme::regular(11.5),
                theme::FAINT,
                width,
            );
            widgets::text(
                painter,
                drawn.right_center(),
                Align2::LEFT_CENTER,
                format!(
                    "{} only",
                    if route == "LAN" {
                        LOCAL_NETWORK_LABEL
                    } else {
                        route
                    }
                ),
                theme::regular(11.5),
                theme::AMBER,
                width - drawn.width(),
            )
        } else if node.is_self {
            widgets::text(
                painter,
                detail_pos,
                Align2::LEFT_CENTER,
                os,
                theme::regular(11.5),
                theme::FAINT,
                width,
            )
        } else if node.online {
            let drawn = widgets::text(
                painter,
                detail_pos,
                Align2::LEFT_CENTER,
                format!("{os} · "),
                theme::regular(11.5),
                theme::FAINT,
                width,
            );
            let (path, color) = path_label(&node.path());
            widgets::text(
                painter,
                drawn.right_center(),
                Align2::LEFT_CENTER,
                path,
                theme::regular(11.5),
                color,
                width - drawn.width(),
            )
        } else {
            let detail = match node.last_seen() {
                Some(at) => format!("{os} · seen {}", backups::ago(at, backups::now())),
                None => os.to_owned(),
            };
            widgets::text(
                painter,
                detail_pos,
                Align2::LEFT_CENTER,
                detail,
                theme::regular(11.5),
                theme::FAINT,
                width,
            )
        };
        if let Some((commit, color, _)) = &build {
            let rest = (width - (detail_end.right() - x)).max(0.0);
            let sep = widgets::text(
                painter,
                detail_end.right_center(),
                Align2::LEFT_CENTER,
                " · ",
                theme::regular(11.5),
                theme::FAINT,
                rest,
            );
            widgets::text(
                painter,
                sep.right_center(),
                Align2::LEFT_CENTER,
                commit,
                theme::regular(11.5),
                *color,
                (rest - sep.width()).max(0.0),
            );
        }
        if mine {
            let left = pos2(rect.right() - 40.0, rect.center().y);
            widgets::paint_badge(painter, left, "You", theme::GREEN, theme::GREEN_SOFT);
        } else if !offline {
            painter.circle_filled(pos2(rect.right() - 14.0, rect.center().y), 4.0, color);
        }

        if let Some(addr) = update_addr {
            if self.remote_updates.iter().any(|job| job.addr == addr) {
                widgets::place(ui, update_rect, widgets::Spinner::default())
                    .on_hover_text(format!("Updating Computer Link on {name}…"));
            } else {
                let label = format!("Update Computer Link on {name}");
                let button = Button::icon_only(Icon::Update, &label).height(update_size);
                if widgets::place(ui, update_rect, button).clicked() {
                    self.start_remote_update(addr, name, ui.ctx());
                    return;
                }
            }
        }

        let response = response.on_hover_cursor(CursorIcon::PointingHand);
        if response.clicked() && !selected {
            self.select_device(name, false);
        }
        let address = node.ipv4().map(|ip| ip.to_string()).unwrap_or_default();
        // Lead with the full name: the row truncates long MagicDNS names.
        let mut hover = match state {
            AppState::Refused(why) => format!("{name}\n{address}\n{why}"),
            _ if device.lan.is_some() => format!(
                "{name}\n{address}\n{label} over the local network. Tailscale can't reach it, \
                 so this uses the pairing saved the last time both were on Tailscale"
            ),
            _ => format!("{name}\n{address}\n{label}"),
        };
        if let Some((_, _, build_hover)) = build {
            hover.push('\n');
            hover.push_str(&build_hover);
        }
        response.on_hover_text(hover);
    }

    /// Selects a computer by name or IP, for one that is not in the list.
    fn manual_address(&mut self, ui: &mut Ui) {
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

    fn host_card(&mut self, ui: &mut Ui) {
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        let hosting = self.host.active();
        #[cfg(any(target_os = "linux", windows, target_os = "macos"))]
        let changing = self.host_job.is_running();
        let selected = self.this_computer_selected();
        widgets::surface().inner_margin(12.0).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                // Hosting controls only — pick this PC from the READY list for Screen /
                // Choose Monitor. Click still selects the local row for convenience.
                let heading = RichText::new("THIS COMPUTER")
                    .font(theme::semibold(11.0))
                    .color(if selected {
                        theme::ACCENT
                    } else {
                        theme::FAINT
                    });
                let select = ui
                    .add(egui::Label::new(heading).sense(Sense::click()))
                    .on_hover_cursor(CursorIcon::PointingHand)
                    .on_hover_text("Select this computer in the device list");
                if select.clicked() && !selected {
                    self.select_local_device();
                }
            });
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
                let mut enabled = self.settings.autostart;
                ui.horizontal_wrapped(|ui| {
                    let toggle = widgets::switch(&mut enabled, "Host at sign-in");
                    if ui.add_enabled(!changing, toggle).changed() {
                        self.host_action(ui.ctx(), hosting::set_autostart(enabled));
                    }
                    if self.settings.autostart
                        && unregistered(&self.registration)
                        && ui
                            .add_enabled(
                                !changing,
                                Button::new("Register").kind(Kind::Ghost).height(24.0),
                            )
                            .clicked()
                    {
                        self.host_action(ui.ctx(), hosting::set_autostart(true));
                    }
                });
                if self.settings.autostart && unregistered(&self.registration) {
                    let text = RichText::new(
                        "Saved as on in settings, but not registered with your OS sign-in items \
                         yet. Click Register or turn this off.",
                    )
                    .small()
                    .color(theme::AMBER);
                    ui.add(egui::Label::new(text).wrap());
                } else if self.settings.autostart
                    && !matches!(self.registration.as_str(), "" | "Enabled")
                {
                    let text = RichText::new(format!(
                        "Saved as on in settings, but sign-in hosting is inactive: {}",
                        self.registration
                    ))
                    .small()
                    .color(theme::AMBER);
                    ui.add(egui::Label::new(text).wrap());
                } else if unregistered(&self.registration) {
                    // The switch registers it, as `cl config` would.
                    let text = RichText::new(
                        "Not registered with your OS sign-in items yet. Turn this on to register.",
                    )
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
            #[cfg(target_os = "linux")]
            let wayland_blocked = !hosting && hosting::is_wayland_session();
            #[cfg(not(target_os = "linux"))]
            let wayland_blocked = false;

            if wayland_blocked {
                let msg = RichText::new(
                    "Wayland session detected — hosting requires a Linux X11 session. You can \
                     still connect to other computers from here; to host, sign out and choose an \
                     X11/Xorg session at login.",
                )
                .small()
                .color(theme::AMBER);
                ui.add(egui::Label::new(msg).wrap());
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
                    if ui
                        .add_enabled(!changing && !wayland_blocked, Button::new(action))
                        .on_disabled_hover_text(if wayland_blocked {
                            "Hosting on Linux requires an X11 desktop session (Wayland is active)"
                        } else {
                            "Updating hosting state…"
                        })
                        .clicked()
                    {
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

    fn workspace(
        &mut self,
        ui: &mut Ui,
        net: &Network,
        me: &str,
        host_transfers: &[crate::transfer::ActiveTransfer],
        wide: bool,
        launcher_xid: Option<u32>,
    ) {
        if !wide {
            // Without the sidebar, filter + menu switch devices and the rest
            // of the sidebar folds away.
            self.search_field(ui, net);
            ui.add_space(6.0);
            self.device_menu(ui, net);
            // Open by default so Start hosting and the address field aren't buried.
            egui::CollapsingHeader::new("This computer")
                .default_open(true)
                .show(ui, |ui| {
                    self.manual_address(ui);
                    self.host_card(ui);
                });
            ui.add_space(GAP - ui.spacing().item_spacing.y);
        }

        let target = self.selection.device.clone();
        let manual = self.manual_target && !target.is_empty();
        let has_other_devices = net.devices.iter().any(|d| !d.node.is_self);
        if target.is_empty()
            && !manual
            && (net.error.is_some() || (!net.refreshing && !has_other_devices))
        {
            self.onboarding_card(ui, net);
            return;
        }
        let local = self.this_computer_selected();
        let device = net
            .devices
            .iter()
            .find(|d| !manual && d.node.short_name() == target);
        let state = device.map(|d| d.state(self.remote_port, net.probe_port));
        // Connecting to a busy host takes its desktop over from the viewer there.
        let can_connect =
            !local && (manual || matches!(state, Some(AppState::Ready | AppState::Busy)));
        let can_share = !local
            && (manual
                || (net.probe_port == Some(self.remote_port)
                    && matches!(state, Some(AppState::Ready | AppState::Busy))));

        let desktop_sessions = self.sessions.iter().filter(|s| !s.is_transfer()).count();

        let lan_pairing = net.lan_pairings.get(&target.to_ascii_lowercase()).copied();

        self.connection_card(
            ui,
            device,
            state,
            lan_pairing,
            can_connect,
            can_share,
            launcher_xid,
            local,
        );
        ui.add_space(GAP - ui.spacing().item_spacing.y);

        // The screen takes whatever the backups list leaves. File transfers live
        // inside the Screen card's Transfers tab so active transfers never shrink
        // the middle view. With the sidebar open, desktop sessions live in that
        // column; folded, they sit below the screen and don't shrink it.
        let backups = match self.backups.list.len() {
            0 => 0.0,
            n => 43.0 + n.min(4) as f32 * (backups::ROW + 1.0) + GAP,
        };
        let mode = self.screen_mode_for(&target);
        let choose_local = local && mode == screen::ScreenMode::ChooseMonitor;
        // Without a picture to show, the card only needs room for why — except
        // Choose Monitor on this computer, Transfers, Agents, and Renders,
        // which need the full well whether or not the computer is hosting.
        let height = if can_share
            || choose_local
            || matches!(
                mode,
                screen::ScreenMode::Transfers
                    | screen::ScreenMode::Agents
                    | screen::ScreenMode::Renders
            ) {
            (ui.available_height() - backups).max(240.0)
        } else {
            screen::compact_height(ui.available_width())
        };
        let why = match state {
            _ if target.is_empty() => "Select a device to see its screen".to_owned(),
            _ if local => {
                "Preview is for other computers. Open Choose Monitor to arrange this computer's displays."
                    .to_owned()
            }
            Some(AppState::Offline) => format!("{target} is offline"),
            Some(AppState::Checking) => format!("Checking whether {target} is hosting…"),
            Some(AppState::Refused(why)) => why.clone(),
            Some(AppState::NotHosting) => {
                format!("{target} isn't hosting, so its screen can't be shown")
            }
            _ => format!("{target} isn't hosting on port {}", self.remote_port),
        };
        let busy = matches!(state, Some(AppState::Busy));
        self.screen_card(
            ui,
            me,
            can_share,
            can_connect,
            busy,
            host_transfers,
            height,
            &why,
        );
        if !self.backups.list.is_empty() {
            ui.add_space(GAP - ui.spacing().item_spacing.y);
            self.backups_card(ui);
        }
        if !wide && desktop_sessions > 0 {
            ui.add_space(GAP - ui.spacing().item_spacing.y);
            self.sessions_card(ui, launcher_xid, false);
        }
    }

    fn onboarding_card(&mut self, ui: &mut Ui, net: &Network) {
        let signed_in = net.error.is_none();
        widgets::surface()
            .inner_margin(Margin::symmetric(20, 18))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    RichText::new(if signed_in {
                        "Connect your other computer"
                    } else {
                        "Welcome to Computer Link"
                    })
                    .font(theme::semibold(17.0))
                    .color(theme::TEXT),
                );
                ui.add_space(4.0);
                let intro = if let Some(err) = &net.error {
                    format!(
                        "{err}. Sign in to Tailscale on this computer and on your other computer \
                         with the same account so they can find each other."
                    )
                } else {
                    "No other computers are signed in to your Tailscale account yet. Follow these \
                     steps to make your first connection:"
                        .to_owned()
                };
                ui.add(egui::Label::new(RichText::new(intro).color(theme::MUTED)).wrap());

                ui.add_space(12.0);
                let steps: [(&str, &str, bool); 4] = [
                    (
                        "1. Sign in to Tailscale on this computer",
                        if signed_in {
                            "Signed in and connected."
                        } else {
                            "Click Sign in below to open the Tailscale login page."
                        },
                        signed_in,
                    ),
                    (
                        "2. Install Computer Link on your other computer",
                        "Sign in to the same Tailscale account there.",
                        false,
                    ),
                    (
                        "3. Click Start hosting on the computer you want to control",
                        "Hosting lets your other same-account devices view the screen and transfer files.",
                        false,
                    ),
                    (
                        "4. Select it in the sidebar and click Connect",
                        "You can also enter a LAN or Tailscale address manually in the sidebar.",
                        false,
                    ),
                ];
                for (title, detail, done) in steps {
                    ui.horizontal_top(|ui| {
                        widgets::dot(ui, if done { theme::GREEN } else { theme::ACCENT });
                        ui.vertical(|ui| {
                            ui.spacing_mut().item_spacing.y = 2.0;
                            ui.label(
                                RichText::new(title)
                                    .font(theme::semibold(13.0))
                                    .color(theme::TEXT),
                            );
                            ui.add(
                                egui::Label::new(RichText::new(detail).small().color(theme::MUTED))
                                    .wrap(),
                            );
                        });
                    });
                    ui.add_space(6.0);
                }

                ui.add_space(6.0);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing = vec2(8.0, 6.0);
                    if !signed_in {
                        let label = if net
                            .error
                            .as_deref()
                            .is_some_and(|e| e.contains("not signed in") || e.contains("NeedsLogin"))
                        {
                            "Sign in to Tailscale"
                        } else {
                            "Open Tailscale controls"
                        };
                        if ui
                            .add(Button::new(label).kind(Kind::Primary).height(32.0))
                            .clicked()
                        {
                            self.tailscale.open(self.rt.handle(), ui.ctx());
                        }
                    }
                    if ui
                        .add(Button::new("Refresh devices").icon(Icon::Refresh).height(32.0))
                        .clicked()
                    {
                        self.refresh(ui.ctx().clone(), true);
                    }
                    if ui
                        .add(Button::new("Run setup").kind(Kind::Outline).height(32.0))
                        .on_hover_text("Check dependencies, Tailscale, firewall, and hosting setup")
                        .clicked()
                    {
                        self.open_setup(ui.ctx());
                    }
                });
            });
    }

    #[allow(clippy::too_many_arguments)]
    fn connection_card(
        &mut self,
        ui: &mut Ui,
        device: Option<&Device>,
        state: Option<&AppState>,
        lan_pairing: Option<bool>,
        ready: bool,
        can_share: bool,
        launcher_xid: Option<u32>,
        local: bool,
    ) {
        let target = self.selection.device.clone();
        let manual = self.manual_target && !target.is_empty();
        widgets::surface()
            .inner_margin(Margin::symmetric(14, 10))
            .show(ui, |ui| {
                let inner_w = ui.available_width();
                ui.set_width(inner_w);
                ui.set_max_width(inner_w);
                device_summary(ui, &target, manual, device, state, local);
                ui.add_space(4.0);
                widgets::rule(ui);
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    ui.set_row_height(32.0);
                    ui.spacing_mut().item_spacing = vec2(8.0, 6.0);
                    let offline = matches!(state, Some(AppState::Offline));
                    if offline && !manual && self.can_wake(&target, device) {
                        // Waking is the only thing an offline computer can do.
                        let wake_name = format!("Wake {target}");
                        let wake = Button::new("Wake")
                            .name(&wake_name)
                            .kind(Kind::Primary)
                            .height(32.0);
                        if ui
                            .add(wake)
                            .on_hover_text("Send the Wake-on-LAN packet saved under Power…")
                            .clicked()
                        {
                            self.wake_device(target.clone(), device);
                        }
                    } else {
                        let busy = matches!(state, Some(AppState::Busy));
                        // This launcher's own session there, or anyone's.
                        let live = self.sessions.iter_mut().enumerate().find_map(|(i, s)| {
                            (s.device == target && s.is_desktop() && s.proc.running()).then_some(i)
                        });
                        let mine = live.is_some();
                        let showable = live.is_some_and(|i| {
                            !self.sessions[i].proc.status().route.is_empty()
                        });
                        let primary = desktop_primary(mine, showable, busy);
                        let why = match state {
                            Some(AppState::Checking) => "Checking whether this device is hosting",
                            Some(AppState::Offline) => {
                                "This device is offline. Set up Wake-on-LAN under Power… to wake \
                                 it from here"
                            }
                            Some(AppState::Refused(why)) => why.as_str(),
                            Some(_) => "Start hosting on that device and check the remote port",
                            None => "Select a device",
                        };
                        let show_name = format!("Show {target}'s session window");
                        let take_over_name = format!("Take over desktop session on {target}");
                        let connect_name = format!("Connect to {target}");
                        let (label, access_name, hover, icon) = match primary {
                            DesktopPrimary::Show => (
                                "Show",
                                show_name.as_str(),
                                "Ask the system to show this session window",
                                None,
                            ),
                            DesktopPrimary::TakeOver => (
                                "Take over",
                                take_over_name.as_str(),
                                "Another computer is in a session on this desktop. Take over ends \
                                 that session",
                                Some(Icon::Arrow),
                            ),
                            DesktopPrimary::Connect => {
                                ("Connect", connect_name.as_str(), SHORTCUTS, Some(Icon::Arrow))
                            }
                        };
                        let mut primary_btn = Button::new(label)
                            .name(access_name)
                            .kind(Kind::Primary)
                            .height(32.0);
                        if let Some(icon) = icon {
                            primary_btn = primary_btn.icon(icon);
                        }
                        if ui
                            .add_enabled(ready, primary_btn)
                            .on_hover_text(hover)
                            .on_disabled_hover_text(why)
                            .clicked()
                        {
                            match primary {
                                DesktopPrimary::Show => {
                                    if let Some(i) = live {
                                        self.sessions[i].proc.show_window(launcher_xid);
                                    }
                                }
                                DesktopPrimary::Connect | DesktopPrimary::TakeOver => {
                                    self.connect(ui.ctx(), target.clone(), target.clone());
                                }
                            }
                        }
                        let ending = self
                            .end_session_job
                            .as_ref()
                            .is_some_and(|(d, _)| d == &target);
                        let label = if ending { "Disconnecting…" } else { "Disconnect" };
                        let disconnect_name = format!("Disconnect desktop session on {target}");
                        let disconnect = Button::new(label)
                            .name(&disconnect_name)
                            .kind(Kind::Danger)
                            .height(32.0);
                        if ui
                            .add_enabled((busy || mine) && !ending, disconnect)
                            .on_hover_text("End the session on this desktop, whichever computer is in it")
                            .on_disabled_hover_text(if ending {
                                "Disconnecting…"
                            } else {
                                "No computer is in a session on this desktop"
                            })
                            .clicked()
                        {
                            let remote_addr = device
                                .map(|d| d.node.dns())
                                .filter(|name| !name.is_empty())
                                .unwrap_or(&target)
                                .to_owned();
                            self.end_session(ui.ctx(), target.clone(), remote_addr);
                        }
                        // Mute for this launcher's viewer. Show is the primary when live.
                        if let Some(i) = live {
                            let status = self.sessions[i].proc.status();
                            if let Some(mic) = &status.microphone {
                                use crate::events::Microphone;
                                let (label, hint, active) = match mic {
                                    Microphone::Off => ("Share mic", "Send your default microphone to this computer (Ctrl+Alt+I)", false),
                                    Microphone::Starting => ("Cancel mic", "Waiting for the microphone", true),
                                    Microphone::Live => ("Stop mic", "Your microphone is live. Stop sharing (Ctrl+Alt+I)", true),
                                    Microphone::Failed(why) => ("Retry mic", why.as_str(), false),
                                };
                                let kind = if active { Kind::Danger } else { Kind::Normal };
                                if ui.add(Button::new(label).kind(kind).height(32.0)).on_hover_text(hint).clicked() {
                                    self.sessions[i].proc.command(if active { "mic-off" } else { "mic-on" });
                                }
                            }
                            if status.audio {
                                let label = if status.muted { "Unmute" } else { "Mute" };
                                if ui
                                    .add(Button::new(label).height(32.0))
                                    .on_hover_text("Ctrl+Alt+M in the session window")
                                    .clicked()
                                {
                                    self.sessions[i].proc.command(if status.muted {
                                        "unmute"
                                    } else {
                                        "mute"
                                    });
                                }
                            }
                        }
                    }
                    // Keep the pair on one wrap line so Terminal stays beside Files.
                    keep_together(ui, 190.0);
                    let files_disabled_reason = match state {
                        _ if local => "Select another computer to browse or send files",
                        Some(AppState::Checking) => "Checking whether this device is hosting…",
                        Some(AppState::Offline) => "This device is offline",
                        Some(AppState::NotHosting) => {
                            "Start hosting on this device to browse or send files"
                        }
                        Some(AppState::Refused(why)) => why.as_str(),
                        _ => "Select an online hosting device first",
                    };
                    let files_btn = Button::new("Files")
                        .icon(Icon::Folder)
                        .kind(Kind::Outline)
                        .height(32.0);
                    if ui
                        .add_enabled(can_share && !target.is_empty(), files_btn)
                        .on_hover_text(
                            "Open the two-pane file browser to send, get, or sync folders 1-to-1",
                        )
                        .on_disabled_hover_text(files_disabled_reason)
                        .clicked()
                    {
                        self.open_two_pane(ui.ctx(), target.clone());
                    }
                    let open = self.terminal.open;
                    let terminal_ready =
                        local || manual || device.is_some_and(super::terminal::can_open);
                    let terminal = Button::new("Terminal")
                        .icon(Icon::Terminal)
                        .kind(if open { Kind::Normal } else { Kind::Outline })
                        .height(32.0);
                    let terminal_click = ui
                        .add_enabled(terminal_ready, terminal)
                        .on_hover_text("Open a shell on the selected computer")
                        .on_disabled_hover_text("Select an online or hosting computer first");
                    // Custom buttons allocate their own click sense; ignore clicks
                    // while the control is disabled.
                    if terminal_ready && terminal_click.clicked() {
                        self.terminal.toggle(ui.ctx());
                    }
                    if (manual || device.is_some())
                        && ui.add(Button::new("Power…").height(32.0)).clicked()
                    {
                        self.open_power_dialog(target.clone(), device);
                    }
                    let remote_hosting_state = match state {
                        Some(AppState::Ready | AppState::Busy) => Some(true),
                        Some(AppState::NotHosting) => Some(false),
                        _ => None,
                    };
                    // Local hosting is controlled from the sidebar host card.
                    if !local
                        && let Some(is_hosting) = remote_hosting_state
                    {
                        let enable = !is_hosting;
                        let changing_this = self
                            .remote_host_job
                            .as_ref()
                            .is_some_and(|(d, _, _)| d == &target);
                        let busy = self.remote_host_job.is_some();
                        let label = match &self.remote_host_job {
                            Some((d, true, _)) if d == &target => format!("Starting {target}…"),
                            Some((d, false, _)) if d == &target => format!("Stopping {target}…"),
                            _ if enable => format!("Start hosting on {target}"),
                            _ => format!("Stop hosting on {target}"),
                        };
                        let hover = if enable {
                            format!(
                                "Ask Computer Link's background power service on {target} to start \
                                 hosting"
                            )
                        } else {
                            format!("Disable Computer Link hosting on {target}")
                        };
                        let button = Button::new(&label).height(32.0);
                        if ui
                            .add_enabled(!busy, button)
                            .on_hover_text(hover)
                            .on_disabled_hover_text(if changing_this {
                                "Updating hosting state…"
                            } else {
                                "Another hosting change is in progress"
                            })
                            .clicked()
                        {
                            let remote_addr = device
                                .map(|d| d.node.dns())
                                .filter(|name| !name.is_empty())
                                .unwrap_or(&target)
                                .to_owned();
                            self.set_remote_hosting(ui.ctx(), target.clone(), remote_addr, enable);
                        }
                    }
                });
                if !local {
                    if let Some(device) = device
                        && matches!(state, Some(AppState::Ready | AppState::Busy))
                        && device.commit.as_deref().is_some_and(|commit| {
                            crate::update::commit().is_some_and(|ours| ours != commit)
                        })
                    {
                        ui.add(egui::Label::new(
                            RichText::new(
                                "Different Computer Link builds. Update both computers together if the connection fails.",
                            )
                            .small()
                            .color(theme::AMBER),
                        ).wrap());
                    }
                    let hint = match state {
                        Some(AppState::NotHosting) => Some(format!(
                            "{target} isn't hosting — start hosting on {target} first to connect \
                             or transfer files."
                        )),
                        Some(AppState::Checking) => Some(format!(
                            "Checking whether {target} is hosting… Click Refresh if this takes \
                             more than a few seconds."
                        )),
                        Some(AppState::Offline) => Some(format!(
                            "{target} is offline. Use Power… to configure Wake-on-LAN."
                        )),
                        Some(AppState::Refused(why)) => Some(why.clone()),
                        _ => None,
                    };
                    if let Some(hint) = hint {
                        ui.add_space(4.0);
                        ui.add(
                            egui::Label::new(RichText::new(hint).small().color(theme::MUTED))
                                .wrap(),
                        );
                    }
                }
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    ui.set_row_height(26.0);
                    ui.spacing_mut().item_spacing = vec2(8.0, 6.0);
                    ui.add(widgets::switch(&mut self.view_only, "View only"))
                        .on_hover_text("Watch without sending keyboard or mouse input");
                    // Reserve each control group so a mid-row leftover never clips
                    // a segmented control at narrow window widths.
                    keep_together(ui, 155.0);
                    ui.label(RichText::new("Mode").color(theme::MUTED))
                        .on_hover_text("Saved per device");
                    let mut mode = self.profile_for(&target);
                    let previous_mode = mode;
                    widgets::segmented(
                        ui,
                        &mut mode,
                        "Mode",
                        &[
                            (
                                Profile::Work,
                                "Work",
                                "Sharp text and UI clarity, using available bandwidth for clean redraws",
                            ),
                            (
                                Profile::Game,
                                "Game",
                                "Lowest input-to-photon latency, borderless fullscreen, the mouse captured while a game hides its pointer, and game controller forwarding",
                            ),
                        ],
                    );
                    if mode != previous_mode {
                        self.set_profile_for(&target, mode);
                    }
                    if mode == Profile::Game {
                        ui.add(widgets::switch(&mut self.game_fullscreen, "Fullscreen"))
                            .on_hover_text(
                                "Start Game sessions in borderless fullscreen (Ctrl+Alt+F toggles anytime)",
                            );
                    }
                    keep_together(ui, 175.0);
                    ui.label(RichText::new("FPS").color(theme::MUTED))
                        .on_hover_text(
                            "Saved per device. Auto keeps today's Game/hardware behavior; \
                             60 always asks for 60; 120 asks for 120 when the decoder can. \
                             The host still clamps by path and mode.",
                        );
                    let mut fps = self.fps_for(&target);
                    let previous_fps = fps;
                    widgets::segmented(
                        ui,
                        &mut fps,
                        "FPS",
                        &[
                            (
                                FpsPreference::Auto,
                                FpsPreference::Auto.label(),
                                "Ask for 120 in Game with a hardware decoder; otherwise 60",
                            ),
                            (
                                FpsPreference::Fps60,
                                FpsPreference::Fps60.label(),
                                "Always request 60 fps",
                            ),
                            (
                                FpsPreference::Fps120,
                                FpsPreference::Fps120.label(),
                                "Request 120 fps when the decoder can; the host still clamps",
                            ),
                        ],
                    );
                    if fps != previous_fps {
                        self.set_fps_for(&target, fps);
                    }
                    if let Some(effective) = self.live_desktop_fps(&target) {
                        let clamped = fps == FpsPreference::Fps120 && effective + 0.5 < 120.0;
                        let note = format!("Effective {effective:.0} fps");
                        let response = ui.label(RichText::new(note).color(theme::MUTED));
                        if clamped {
                            response.on_hover_text(
                                "The host clamped this below 120 by path, mode, or decoder",
                            );
                        }
                    }
                    if let Some(device) = device.filter(|device| device.displays.screens.len() > 1)
                    {
                        self.monitor_picker(ui, &target, device);
                    }
                    self.picture_controls(ui);
                    let show_local_wifi = !local && !manual && !target.is_empty();
                    let route = self.route;
                    let tailscale_ready = device.is_some_and(|d| {
                        d.node.online
                            && matches!(state, Some(AppState::Ready | AppState::Busy))
                            && d.lan.is_none()
                    });
                    let busy = self.lan_pair_job.is_some();
                    let can_select_local_wifi =
                        show_local_wifi && !busy && (lan_pairing.is_some() || tailscale_ready);
                    let local_wifi_hint = if lan_pairing == Some(true) {
                        "Paired over Tailscale. Connect directly on the same Wi-Fi without \
                         Tailscale."
                    } else {
                        "Save a local Wi-Fi pairing over Tailscale so this computer can connect \
                         on the same Wi-Fi without Tailscale."
                    };
                    let local_wifi_disabled_hint = if busy {
                        "Updating local Wi-Fi pairing…"
                    } else {
                        "Connect via Tailscale first to enable local Wi-Fi without Tailscale"
                    };
                    let mut route_options = vec![
                        widgets::Segment {
                            value: Route::Auto,
                            label: "Auto",
                            hint: "Prefer local Wi-Fi/Ethernet when on the same network, \
                                   otherwise use Tailscale",
                            enabled: true,
                            disabled_hint: "",
                            badge: None,
                        },
                        widgets::Segment {
                            value: Route::Lan,
                            label: "LAN only",
                            hint: "Connect only over local Wi-Fi/Ethernet. Fails instead of using \
                                   Tailscale",
                            enabled: true,
                            disabled_hint: "",
                            badge: None,
                        },
                    ];
                    if show_local_wifi {
                        route_options.push(widgets::Segment {
                            value: Route::LocalWifi,
                            label: "Local Wi-Fi (no Tailscale)",
                            hint: local_wifi_hint,
                            enabled: can_select_local_wifi,
                            disabled_hint: local_wifi_disabled_hint,
                            badge: None,
                        });
                    }
                    route_options.push(widgets::Segment {
                        value: Route::Tailscale,
                        label: "Tailscale only",
                        hint: "Use Tailscale only and require Tailscale to connect",
                        enabled: true,
                        disabled_hint: "",
                        badge: None,
                    });
                    let route_label_w =
                        widgets::text_width(ui, "Connect over", theme::regular(13.0)).ceil();
                    let route_group_w = route_label_w
                        + widgets::segmented_options_width(ui, &route_options)
                        + ui.spacing().item_spacing.x * 3.0
                        + 20.0;
                    keep_together(ui, route_group_w);
                    ui.label(RichText::new("Connect over").color(theme::MUTED))
                        .on_hover_text("Shared with this device, which uses it to connect back");
                    widgets::segmented_options(ui, &mut self.route, "Connect over", &route_options);
                    if self.route != route {
                        if self.route == Route::LocalWifi {
                            self.set_local_wifi(
                                ui.ctx(),
                                target.clone(),
                                device.map(|d| d.node.clone()),
                                true,
                                route,
                            );
                        } else {
                            self.choose_route(ui.ctx());
                            if self.route == Route::Tailscale && lan_pairing == Some(true) {
                                self.set_local_wifi(ui.ctx(), target.clone(), None, false, route);
                            }
                        }
                    }
                });
                // Rarely changed, so folded away. The heading says when
                // something isn't the default.
                let mut changed = Vec::new();
                if self.remote_port != crate::proto::DEFAULT_PORT {
                    changed.push(format!("port {}", self.remote_port));
                }
                let decoder = self.decoder.trim();
                if !decoder.is_empty() {
                    let name = media::codec_name(decoder).unwrap_or(decoder);
                    changed.push(format!("{name} decoder"));
                }
                let heading = if changed.is_empty() {
                    "Advanced".to_owned()
                } else {
                    format!("Advanced · {}", changed.join(", "))
                };
                let heading = RichText::new(heading).small().color(theme::MUTED);
                egui::CollapsingHeader::new(heading)
                    .id_salt("connection_advanced")
                    .show(ui, |ui| {
                        self.ensure_capabilities(ui.ctx());
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 10.0;
                            port_setting(ui, "Remote port", &mut self.remote_port);
                            let decoders = self
                                .capabilities
                                .as_ref()
                                .and_then(|r| r.as_ref().ok())
                                .map_or(&[][..], |c| &c.decoders);
                            keep_together(ui, 260.0);
                            codec_setting(ui, "Decoder", &mut self.decoder, decoders);
                        });
                    });
            });
    }

    /// Contrast and color for this computer's viewer. A change reaches a session
    /// that is already open.
    pub(super) fn picture_controls(&mut self, ui: &mut Ui) {
        let mut picture = self.picture;
        keep_together(ui, 360.0);
        ui.label(RichText::new("Picture").color(theme::MUTED))
            .on_hover_text(
                "Contrast and color on this computer. OpenGL applies this on the video sink \
                 with no extra queue, and an open session updates immediately",
            );
        ui.add(widgets::switch(&mut picture.contrast, "Contrast"))
            .on_hover_text("Raise contrast. Subtle is 1.025, Strong is 1.08");
        ui.add(widgets::switch(&mut picture.color, "Color"))
            .on_hover_text("Raise saturation. Subtle is 1.04, Strong is 1.12");
        let adjustable = picture.contrast || picture.color;
        let subtle = if adjustable {
            "Small lift: contrast 1.025, color 1.04"
        } else {
            "Turn on Contrast or Color to use this"
        };
        let strong = if adjustable {
            "Larger lift: contrast 1.08, color 1.12"
        } else {
            "Turn on Contrast or Color to use this"
        };
        ui.add_enabled_ui(adjustable, |ui| {
            widgets::segmented(
                ui,
                &mut picture.strength,
                "Picture strength",
                &[
                    (media::PictureStrength::Subtle, "Subtle", subtle),
                    (media::PictureStrength::Strong, "Strong", strong),
                ],
            );
        });
        if picture != self.picture {
            self.picture = picture;
            self.push_picture();
        }
    }

    /// Monitor menu for a host that reported more than one screen.
    fn monitor_picker(&mut self, ui: &mut Ui, target: &str, device: &Device) {
        let screens = &device.displays.screens;
        let saved = self.monitor_for(target);
        // Only clear when the host reported a non-empty list that no longer
        // includes the saved name. An empty probe must not wipe the preference.
        if !screens.is_empty()
            && saved
                .as_ref()
                .is_some_and(|name| screens.iter().all(|screen| &screen.name != name))
        {
            self.set_monitor_for(target, None);
        }
        let saved = self.monitor_for(target);
        let label = |screen: &crate::proto::HostDisplay| {
            let name = crate::displays::friendly_name(screen);
            if screen.primary {
                format!("{name} {}x{}, primary", screen.width, screen.height)
            } else {
                format!("{name} {}x{}", screen.width, screen.height)
            }
        };
        let caption = if let Some(name) = saved.as_deref()
            && let Some(screen) = screens.iter().find(|screen| screen.name == name)
        {
            label(screen)
        } else if device.displays.whole {
            "All displays".to_string()
        } else {
            "Default".to_string()
        };
        keep_together(ui, 230.0);
        ui.label(RichText::new("Monitor").color(theme::MUTED))
            .on_hover_text(
                "Which screen to capture. Also set by clicking a display under Choose Monitor.",
            );
        let mut chosen = saved.clone();
        let response = egui::ComboBox::from_id_salt(("host-monitor", target))
            .width(180.0)
            .selected_text(caption)
            .show_ui(ui, |ui| {
                if device.displays.whole {
                    ui.selectable_value(&mut chosen, None, "All displays");
                }
                for screen in screens {
                    ui.selectable_value(&mut chosen, Some(screen.name.clone()), label(screen));
                }
            });
        let hover = if device.displays.whole {
            "All displays captures the whole desktop. A named monitor captures only that screen."
        } else {
            "Default is the monitor this computer already captures. Pick one to choose."
        };
        response.response.on_hover_text(hover);
        if chosen != saved {
            self.set_monitor_for(target, chosen);
        }
    }

    fn sessions_card(&mut self, ui: &mut Ui, launcher_xid: Option<u32>, compact: bool) {
        let mut dismiss = None;
        widgets::card(ui, None, |ui| {
            let count = self.sessions.iter().filter(|s| !s.is_transfer()).count();
            let desktop = self
                .sessions
                .iter_mut()
                .any(|s| s.is_desktop() && s.proc.running());
            // Inline chips need a wide header. The device column keeps the
            // info icon; a folded window wraps the chips under the heading.
            let inline_shortcuts = desktop && !compact && ui.available_width() >= SIDEBAR_FROM;
            widgets::card_header(
                ui,
                None,
                "Sessions",
                |_| {},
                |ui| {
                    if count > 0 {
                        ui.label(RichText::new(count.to_string()).color(theme::FAINT));
                    }
                    if desktop {
                        let small = |text: &str| RichText::new(text).small().color(theme::FAINT);
                        ui.spacing_mut().item_spacing.x = 6.0;
                        ui.add_space(8.0);
                        let tip = format!(
                            "{SHORTCUTS}.\nDrop files on a session window to send them to that host."
                        );
                        widgets::icon(ui, Icon::Info, 14.0, theme::FAINT);
                        ui.label(small("Shortcuts")).on_hover_text(&tip);
                        if inline_shortcuts {
                            for (keys, action) in KEYS {
                                ui.add_space(4.0);
                                widgets::key(ui, keys);
                                ui.label(small(action));
                            }
                        }
                    }
                },
            );
            if desktop && !inline_shortcuts && !compact {
                let small = |text: &str| RichText::new(text).small().color(theme::FAINT);
                egui::Frame::new()
                    .inner_margin(Margin {
                        left: 14,
                        right: 14,
                        top: 2,
                        bottom: 8,
                    })
                    .show(ui, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing = vec2(8.0, 4.0);
                            for (keys, action) in KEYS {
                                widgets::key(ui, keys);
                                ui.label(small(action));
                            }
                        });
                    });
            }
            let mut row_index = 0usize;
            for (i, session) in self.sessions.iter_mut().enumerate() {
                if session.is_transfer() {
                    continue;
                }
                if row_index > 0 {
                    widgets::rule(ui);
                }
                row_index += 1;
                if session_row(ui, session, launcher_xid) {
                    dismiss = Some(i);
                }
            }
        });
        if let Some(i) = dismiss {
            self.sessions.remove(i);
        }
    }
}

/// Whether Tailscale is connected and as whom. Clicking it opens the
/// Tailscale configuration dialog. Narrower than 1000 points it leaves out
/// the address, and narrower than 700 the "Tailscale" label.
fn tailscale_chip(ui: &mut Ui, net: &Network, width: f32) -> bool {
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
    fn live_desktop_fps(&mut self, device: &str) -> Option<f64> {
        self.sessions.iter_mut().find_map(|session| {
            (session.device == device && session.is_desktop() && session.proc.running())
                .then(|| session.proc.status().stream_stats.map(|s| s.fps))
                .flatten()
        })
    }

    /// Watches `device`'s load, or stops when `None`, and returns the latest
    /// pre-built snapshot. A new route or port reconnects.
    fn follow_load(
        &mut self,
        ctx: &egui::Context,
        device: Option<&str>,
    ) -> Option<std::sync::Arc<crate::hardware::Snapshot>> {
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
        self.load.as_ref().and_then(|l| l.watcher.latest_snapshot())
    }
}

/// The selected device's name, system, address and hosting state.
fn device_summary(
    ui: &mut Ui,
    target: &str,
    manual: bool,
    device: Option<&Device>,
    state: Option<&AppState>,
    local: bool,
) {
    let width = ui.available_width();
    ui.allocate_ui_with_layout(
        vec2(width, 46.0),
        Layout::right_to_left(Align::Center),
        |ui| {
            if let Some(state) = state {
                let (label, color, fill) = state_style(state);
                let pill = widgets::pill(ui, label, color, fill);
                if let AppState::Refused(why) = state {
                    pill.on_hover_text(why);
                }
            } else if local {
                // Fallback when Tailscale has not listed this machine yet.
                widgets::pill(ui, "This computer", theme::ACCENT, theme::ACCENT_SOFT);
            } else if manual {
                widgets::pill(ui, "Manual address", theme::MUTED, theme::RAISED);
            }
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                let symbol = device.map_or(Icon::Monitor, |d| device_icon(&d.node.os));
                widgets::tile(ui, symbol, 46.0, theme::ACCENT_SOFT, theme::ACCENT);
                ui.add_space(6.0);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 1.0;
                    let title = if target.is_empty() {
                        "Select a device"
                    } else if local && device.is_none() {
                        "This computer"
                    } else {
                        target
                    };
                    let title = RichText::new(title).font(theme::semibold(20.0));
                    ui.add(egui::Label::new(title).truncate());
                    ui.horizontal(|ui| {
                        ui.spacing_mut().item_spacing.x = 14.0;
                        let muted = |text: String| RichText::new(text).color(theme::MUTED);
                        if let Some(d) = device {
                            ui.label(muted(os_name(&d.node.os).to_owned()));
                            if let Some(ip) = d.node.ipv4() {
                                ui.label(muted(ip.to_string()).monospace());
                            }
                            if d.node.is_self {
                                ui.label(muted("This computer".to_owned()));
                            } else if d.node.online {
                                let (path, color) = path_label(&d.node.path());
                                let color = if color == theme::AMBER {
                                    color
                                } else {
                                    theme::MUTED
                                };
                                // Same short wording as the device list. The old
                                // "Tailscale path: …" prefix truncated away the
                                // Direct / Relay value in the card subtitle.
                                let text = RichText::new(&path).color(color);
                                let label = ui.add(egui::Label::new(text).truncate());
                                let hover = match d.node.path() {
                                    tailnet::Path::Relay(_) => {
                                        "Traffic goes through a Tailscale relay, which adds delay. The path stays encrypted"
                                    }
                                    tailnet::Path::Direct(_) => {
                                        "Direct Tailscale path (peer-to-peer)."
                                    }
                                    tailnet::Path::Unknown => {
                                        "Tailscale has not reported a path to this computer yet."
                                    }
                                };
                                label.on_hover_text(hover);
                            }
                            build_label(ui, d);
                        } else if local {
                            ui.label(muted(
                                "Choose Monitor arranges this computer's displays.".to_owned(),
                            ));
                        } else if manual {
                            ui.label(muted("Typed address".to_owned()));
                        } else {
                            // "List" is wrong in a narrow window, where devices are a menu.
                            ui.label(muted(
                                "Pick a computer, or type its Tailscale name or address."
                                    .to_owned(),
                            ));
                        }
                    });
                });
            });
        },
    );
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

/// Row height in the device column. Show and Mute sit under the name; a
/// single Dismiss or Stop stays on the name's row.
fn sidebar_row_height(session: &Session) -> f32 {
    let running = session.proc.child.is_some() && session.proc.exited.is_none();
    let status = session.proc.status();
    let desktop = running && session.is_desktop();
    if desktop && (!status.route.is_empty() || status.audio) {
        SESSION_ROW + SESSION_BUTTONS
    } else {
        SESSION_ROW
    }
}

enum ColumnCommand {
    Show,
    Mute,
    Primary,
}

/// A session row for the device column. Show and Mute move under the name
/// when they would cover it.
fn session_row_column(ui: &mut Ui, session: &mut Session, launcher_xid: Option<u32>) -> bool {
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

/// One outgoing session. Returns whether a finished one was dismissed.
fn session_row(ui: &mut Ui, session: &mut Session, launcher_xid: Option<u32>) -> bool {
    if ui.available_width() < SESSION_COLUMN_FROM {
        return session_row_column(ui, session, launcher_xid);
    }
    let running = session.proc.running();
    let status = session.proc.status();
    let state = session.proc.display_state(running, &status);
    let waiting = state.starts_with("Connecting") || state.starts_with("No shared");
    let (rect, response) = widgets::row(ui, SESSION_ROW, Sense::hover());
    let painter = ui.painter();
    let middle = rect.center().y;
    let dot = if !running {
        theme::FAINT
    } else if waiting {
        theme::AMBER
    } else {
        theme::GREEN
    };
    painter.circle_filled(pos2(rect.left() + 18.0, middle), 4.0, dot);

    let (action, kind) = session_action(running, session.is_desktop());
    let button = Button::new(action).kind(kind);
    let button_size = vec2(button.width(ui), 28.0);
    let button_rect = Rect::from_min_size(
        pos2(rect.right() - 14.0 - button_size.x, middle - 14.0),
        button_size,
    );

    let name_x = rect.left() + 34.0;
    let name_width = (rect.width() * 0.26).clamp(110.0, 260.0);
    widgets::text(
        painter,
        pos2(name_x, middle - 9.0),
        Align2::LEFT_CENTER,
        session.device.clone(),
        theme::semibold(13.0),
        if running { theme::TEXT } else { theme::MUTED },
        name_width,
    );
    let mode = if status.size.is_empty() {
        session.mode.to_owned()
    } else {
        format!("{} · {}", session.mode, status.size)
    };
    widgets::text(
        painter,
        pos2(name_x, middle + 10.0),
        Align2::LEFT_CENTER,
        mode,
        theme::regular(11.5),
        theme::MUTED,
        name_width,
    );

    let desktop = running && session.is_desktop();
    let mut controls_left = button_rect.left();
    let mut place_control = |label| {
        let button = Button::new(label);
        let size = vec2(button.width(ui), 28.0);
        controls_left -= 8.0 + size.x;
        let rect = Rect::from_min_size(pos2(controls_left, middle - 14.0), size);
        (button, rect)
    };
    let mute = (desktop && status.audio)
        .then(|| place_control(if status.muted { "Unmute" } else { "Mute" }));
    let show = (desktop && !status.route.is_empty()).then(|| place_control("Show"));

    // Stream numbers, from the right.
    let mut right = controls_left - 20.0;
    let stats = stream_stats(status.stream_stats);
    if running && rect.width() >= 700.0 {
        for (value, unit) in stats.iter().rev() {
            let unit = widgets::text(
                painter,
                pos2(right, middle + 1.0),
                Align2::RIGHT_CENTER,
                *unit,
                theme::regular(11.5),
                theme::MUTED,
                60.0,
            );
            let value = widgets::text(
                painter,
                pos2(unit.left() - 4.0, middle),
                Align2::RIGHT_CENTER,
                value,
                theme::mono(12.5),
                theme::TEXT,
                60.0,
            );
            right = value.left() - 16.0;
        }
    }

    let state_x = name_x + name_width + 14.0;
    let badge = route_badge(&status.route, status.relayed);
    let badge_width = if badge.is_some() { 104.0 } else { 0.0 };
    let state_width = right - state_x - badge_width;
    let second = !status.files.is_empty();
    let state_y = if second { middle - 9.0 } else { middle };
    let drawn = widgets::text(
        painter,
        pos2(state_x, state_y),
        Align2::LEFT_CENTER,
        state.clone(),
        theme::regular(12.5),
        if running { theme::TEXT } else { theme::MUTED },
        state_width,
    );
    if let Some((label, color, fill)) = badge
        && state_width > 40.0
    {
        let left = pos2(drawn.right() + 8.0, state_y);
        widgets::paint_badge(painter, left, label, color, fill);
    }
    if second {
        widgets::text(
            painter,
            pos2(state_x, middle + 10.0),
            Align2::LEFT_CENTER,
            status.files.clone(),
            theme::regular(11.5),
            theme::MUTED,
            right - state_x,
        );
    }

    // The full text, for anything cut off above.
    let details = [state.as_str(), &status.stats, &status.files]
        .into_iter()
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    if !details.is_empty() {
        response.on_hover_text(details);
    }
    if let Some((button, rect)) = show
        && widgets::place(ui, rect, button)
            .on_hover_text(format!(
                "Ask the system to show {}'s session window",
                session.device
            ))
            .clicked()
    {
        session.proc.show_window(launcher_xid);
    }
    if let Some((button, rect)) = mute
        && widgets::place(ui, rect, button)
            .on_hover_text("Ctrl+Alt+M in the session window")
            .clicked()
    {
        session
            .proc
            .command(if status.muted { "unmute" } else { "mute" });
    }
    let response = widgets::place(ui, button_rect, button);
    let response = if desktop {
        response.on_hover_text("Ctrl+Alt+Q in the session window")
    } else {
        response
    };
    if response.clicked() {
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
    progress_color: Color32,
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

    // Middle right: percentage, bytes, speed, or error message.
    let mid_right_rect = if !view.progress_text.is_empty() {
        widgets::text(
            painter,
            pos2(right, mid_y),
            Align2::RIGHT_CENTER,
            view.progress_text.clone(),
            theme::mono(11.5),
            view.progress_color,
            ((right - left) * 0.62).max(80.0),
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

/// Action clicked on a transfer session row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum TransferRowAction {
    None,
    Dismiss,
    Retry,
}

/// An outgoing `File transfer` or `Folder sync` session row with `A → B`
/// direction, destination, progress bar and ETA.
pub(super) fn transfer_session_row(
    ui: &mut Ui,
    session: &mut Session,
    me: &str,
) -> TransferRowAction {
    let running = session.proc.running();
    let status = session.proc.status();
    let state = session.proc.display_state(running, &status);
    let waiting = state.starts_with("Connecting") || state.starts_with("No shared");
    let failed = status.error.is_some()
        || (!running && !session.proc.stopped && state.starts_with("Stopped ("));
    let can_retry = !running && (failed || session.proc.stopped) && session.retry_send.is_some();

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
    let retry_btn = can_retry.then(|| Button::new("Retry").icon(Icon::Refresh).kind(Kind::Outline));
    let retry_rect = retry_btn.as_ref().map(|b| {
        let size = vec2(b.width(ui), 28.0);
        Rect::from_min_size(
            pos2(button_rect.left() - 6.0 - size.x, rect.center().y - 14.0),
            size,
        )
    });
    let content_right = retry_rect
        .map(|r| r.left() - 14.0)
        .unwrap_or(button_rect.left() - 14.0);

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
        ("Failed".to_owned(), theme::RED, true)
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
    } else if failed {
        status
            .error
            .as_deref()
            .filter(|e| !e.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| state.clone())
    } else if !status.files.is_empty() {
        status.files.clone()
    } else {
        state.clone()
    };
    let progress_color = if failed { theme::RED } else { theme::MUTED };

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
        progress_color,
        percent,
        bar_color,
        hover: hover_lines.join("\n"),
    };
    paint_transfer_row(ui.painter(), rect, content_right, &view);
    response.on_hover_text(view.hover);

    if let (Some(retry_rect), Some(retry_btn)) = (retry_rect, retry_btn)
        && widgets::place(ui, retry_rect, retry_btn)
            .on_hover_text("Send these files again using the current destination folder")
            .clicked()
    {
        return TransferRowAction::Retry;
    }

    if widgets::place(ui, button_rect, button).clicked() {
        if running {
            session.proc.stop();
        } else {
            return TransferRowAction::Dismiss;
        }
    }
    TransferRowAction::None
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
        progress_color: theme::MUTED,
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

pub(super) fn codec_setting(ui: &mut Ui, label: &str, value: &mut String, candidates: &[String]) {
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
            for candidate in candidates {
                let candidate = candidate.as_str();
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

/// Starts a new line unless `width` still fits on this one, so a label stays
/// beside its control.
fn keep_together(ui: &mut Ui, width: f32) {
    let at_line_start = ui.cursor().min.x <= ui.max_rect().min.x + 1.0;
    if ui.available_size_before_wrap().x < width {
        if !at_line_start {
            ui.end_row();
        }
    } else if !at_line_start {
        ui.separator();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn hardware_watch_follows_can_share_including_a_busy_session() {
        assert!(watch_hardware(true, "room-pc"));
        assert!(!watch_hardware(false, "room-pc"));
        assert!(!watch_hardware(true, ""));
    }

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
            lan_pairings: Arc::default(),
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
    fn monitor_menu_names_the_saved_screen_when_the_host_has_several() {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let mut app = Gui::new(&eframe::CreationContext::_new_kittest(ctx.clone())).unwrap();
        app.selection.device = "room-pc".into();
        app.set_monitor_for("room-pc", Some("HDMI-0".into()));
        let device = Device {
            node: Node {
                host_name: "room-pc".into(),
                online: true,
                ..Node::default()
            },
            app: AppState::Ready,
            lan: None,
            commit: None,
            can_update: false,
            displays: crate::proto::HostDisplays {
                whole: true,
                screens: vec![
                    crate::proto::HostDisplay {
                        index: 0,
                        name: "DP-1".into(),
                        x: 0,
                        y: 0,
                        width: 1920,
                        height: 1080,
                        primary: true,
                    },
                    crate::proto::HostDisplay {
                        index: 1,
                        name: "HDMI-0".into(),
                        x: 1920,
                        y: 0,
                        width: 1920,
                        height: 1080,
                        primary: false,
                    },
                ],
            },
            choose_monitor: false,
        };
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(980.0, 420.0))),
                ..Default::default()
            },
            |ui| {
                app.connection_card(
                    ui,
                    Some(&device),
                    Some(&AppState::Ready),
                    None,
                    true,
                    true,
                    None,
                    false,
                );
            },
        );
        let texts: Vec<_> = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) => Some(text.galley.job.text.clone()),
                _ => None,
            })
            .collect();
        output.textures_delta.clear();
        assert!(
            texts.iter().any(|text| text == "Monitor"),
            "the monitor menu should be labelled; got {texts:?}"
        );
        assert!(
            texts.iter().any(|text| text.contains("HDMI-0")),
            "the saved monitor should be the closed value; got {texts:?}"
        );
        assert!(
            texts
                .iter()
                .any(|text| text == "Local Wi-Fi (no Tailscale)"),
            "the local Wi-Fi option should be shown in Connect over; got {texts:?}"
        );
    }

    #[test]
    fn stream_stats_label_the_round_trip() {
        let stats = stream_stats(Some(super::super::StreamStats {
            fps: 60.0,
            mbit_per_sec: 12.5,
            rtt_ms: 240.0,
        }));
        assert_eq!(
            stats,
            vec![
                ("60".into(), "fps"),
                ("12.5".into(), "Mbit/s"),
                ("240.0".into(), "ms RTT"),
            ]
        );
    }

    #[test]
    fn activity_bar_shortens_debug_label_when_narrow() {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let mut app = Gui::new(&eframe::CreationContext::_new_kittest(ctx.clone())).unwrap();
        let mut paint = |width: f32| {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(width, 80.0))),
                    ..Default::default()
                },
                |ui| app.activity_bar(ui),
            );
            output.textures_delta.clear();
            output
                .shapes
                .iter()
                .filter_map(|shape| match &shape.shape {
                    egui::Shape::Text(text) => Some(text.galley.job.text.clone()),
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let narrow = paint(560.0);
        assert!(
            narrow.iter().any(|t| t == "Debug logs"),
            "narrow texts: {narrow:?}"
        );
        assert!(
            !narrow.iter().any(|t| t == "Debug logs for new sessions"),
            "narrow texts: {narrow:?}"
        );
        let wide = paint(900.0);
        assert!(
            wide.iter().any(|t| t == "Debug logs for new sessions"),
            "wide texts: {wide:?}"
        );
    }

    #[test]
    fn activity_bar_keeps_toggle_visible_when_log_expanded() {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let mut app = Gui::new(&eframe::CreationContext::_new_kittest(ctx.clone())).unwrap();
        app.show_log = true;
        {
            let mut log = app.log.lock().unwrap();
            for i in 0..40 {
                log.push_back(format!("line {i}: session output sample"));
            }
        }
        let viewport = Rect::from_min_size(egui::Pos2::ZERO, vec2(1200.0, 600.0));
        let mut output = egui::FullOutput::default();
        for _ in 0..3 {
            output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(viewport),
                    ..Default::default()
                },
                |ui| app.activity_bar(ui),
            );
            output.textures_delta.clear();
        }
        let activity_pos = output.shapes.iter().find_map(|c| {
            if let egui::Shape::Text(t) = &c.shape
                && t.galley.job.text == "Activity"
            {
                Some((t.pos, c.clip_rect))
            } else {
                None
            }
        });
        let (pos, clip) = activity_pos.expect("Activity toggle should be rendered");
        assert!(
            pos.y >= clip.top() - 1.0 && pos.y + 10.0 <= viewport.bottom(),
            "Activity button pos={pos:?} clip={clip:?} fell outside viewport={viewport:?}"
        );
    }

    #[test]
    fn device_summary_does_not_show_relay_for_this_computer() {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let device = Device {
            node: Node {
                host_name: "room-pc".into(),
                online: true,
                is_self: true,
                relay: "sin".into(),
                tailscale_ips: vec!["100.84.147.92".parse().unwrap()],
                os: "windows".into(),
                ..Node::default()
            },
            app: AppState::Ready,
            lan: None,
            commit: Some("d08c17c".into()),
            can_update: false,
            displays: crate::proto::HostDisplays::default(),
            choose_monitor: true,
        };
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(600.0, 80.0))),
                ..Default::default()
            },
            |ui| {
                device_summary(
                    ui,
                    "room-pc",
                    false,
                    Some(&device),
                    Some(&AppState::Ready),
                    true,
                );
            },
        );
        output.textures_delta.clear();
        let texts: Vec<_> = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) => Some(text.galley.job.text.clone()),
                _ => None,
            })
            .collect();
        assert!(
            !texts.iter().any(|t| t.contains("Relay")),
            "local device should not display Relay: {texts:?}"
        );
        assert!(
            texts.iter().any(|t| t == "This computer"),
            "local device summary should say This computer: {texts:?}"
        );
    }

    #[test]
    fn connect_over_label_stays_beside_route_buttons() {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let mut app = Gui::new(&eframe::CreationContext::_new_kittest(ctx.clone())).unwrap();
        let peer = Node {
            host_name: "wong2014-ms-7d14".into(),
            online: true,
            cur_addr: "10.77.0.1:41641".into(),
            tailscale_ips: vec!["100.86.235.83".parse().unwrap()],
            os: "linux".into(),
            ..Node::default()
        };
        let device = Device {
            node: peer,
            app: AppState::Ready,
            lan: None,
            commit: Some("d08c17c".into()),
            can_update: false,
            displays: crate::proto::HostDisplays::default(),
            choose_monitor: true,
        };
        app.selection.device = "wong2014-ms-7d14".into();
        // Width matching the middle workspace column in a 1920px maximized window
        // where "Connect over" previously stayed stranded on the first row.
        let mut output = egui::FullOutput::default();
        for _ in 0..3 {
            output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(1280.0, 260.0))),
                    ..Default::default()
                },
                |ui| {
                    app.connection_card(
                        ui,
                        Some(&device),
                        Some(&AppState::Ready),
                        None,
                        true,
                        true,
                        None,
                        false,
                    );
                },
            );
            output.textures_delta.clear();
        }
        let find_y = |label: &str| {
            output.shapes.iter().find_map(|c| {
                if let egui::Shape::Text(t) = &c.shape
                    && t.galley.job.text == label
                {
                    Some(t.pos.y)
                } else {
                    None
                }
            })
        };
        let label_y = find_y("Connect over").expect("Connect over label");
        let option_y = find_y("Local Wi-Fi (no Tailscale)").expect("Local Wi-Fi option");
        assert!(
            (label_y - option_y).abs() < 12.0,
            "Connect over label (y={label_y}) should stay on the same row as its route buttons (y={option_y})"
        );
    }

    #[test]
    fn narrow_workspace_opens_this_computer_section() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let mut app = Gui::new(&eframe::CreationContext::_new_kittest(ctx.clone())).unwrap();
        let net = Network {
            me: None,
            error: None,
            shields_up: false,
            devices: Arc::default(),
            lan_pairings: Arc::default(),
            refreshing: false,
            probe_port: None,
        };
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(560.0, 720.0))),
                ..Default::default()
            },
            |ui| app.workspace(ui, &net, "This computer", &[], false, None),
        );
        let labels: Vec<_> = output
            .platform_output
            .accesskit_update
            .unwrap()
            .nodes
            .into_iter()
            .filter_map(|(_, node)| node.label().map(str::to_owned))
            .collect();
        assert!(
            labels.iter().any(|label| label == "This computer"),
            "missing This computer header among {labels:?}"
        );
        assert!(
            labels.iter().any(|label| label == "Computer address"),
            "address field should be visible when This computer starts open; got {labels:?}"
        );
        assert!(
            labels.iter().any(|label| label == "Filter devices"),
            "narrow layout should keep the filter (Ctrl+K); got {labels:?}"
        );
        let texts: Vec<_> = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) => Some(text.galley.job.text.clone()),
                _ => None,
            })
            .collect();
        output.textures_delta.clear();
        assert!(
            texts
                .iter()
                .any(|text| text.contains("Connect your other computer")),
            "empty narrow workspace should show the onboarding guide; got {texts:?}"
        );
    }

    #[test]
    fn device_summary_keeps_tailscale_path_readable() {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let device = Device {
            node: Node {
                host_name: "wongs-macbook-air".into(),
                online: true,
                cur_addr: "100.78.134.53:41641".into(),
                tailscale_ips: vec!["100.78.134.53".parse().unwrap()],
                os: "macOS".into(),
                ..Node::default()
            },
            app: AppState::Ready,
            lan: None,
            // A commit label sits beside the path and used to crowd it out.
            commit: Some("7e91f0d000000000000000000000000000000000".into()),
            can_update: false,
            displays: crate::proto::HostDisplays::default(),
            choose_monitor: false,
        };
        let mut output = ctx.run_ui(
            egui::RawInput {
                // Middle-column width that truncated "Tailscale path: Direct".
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(420.0, 80.0))),
                ..Default::default()
            },
            |ui| {
                device_summary(
                    ui,
                    "wongs-macbook-air",
                    false,
                    Some(&device),
                    Some(&AppState::Ready),
                    false,
                );
            },
        );
        output.textures_delta.clear();
        let texts: Vec<_> = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) => Some(text.galley.job.text.clone()),
                _ => None,
            })
            .collect();
        assert!(
            texts.iter().any(|text| text == "Direct"),
            "path value should stay readable beside the commit; got {texts:?}"
        );
        assert!(
            texts.iter().any(|text| text == "7e91f0d"),
            "short commit should stay readable beside the path; got {texts:?}"
        );
    }

    #[test]
    fn device_menu_closed_value_includes_hosting_state() {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let mut app = Gui::new(&eframe::CreationContext::_new_kittest(ctx.clone())).unwrap();
        app.selection.device = "workshop".into();
        let device = Device {
            node: Node {
                host_name: "workshop".into(),
                online: true,
                ..Node::default()
            },
            app: AppState::Ready,
            lan: None,
            commit: None,
            can_update: false,
            displays: crate::proto::HostDisplays::default(),
            choose_monitor: false,
        };
        let net = Network {
            me: None,
            error: None,
            shields_up: false,
            devices: Arc::new(vec![device]),
            lan_pairings: Arc::default(),
            refreshing: false,
            probe_port: Some(app.remote_port),
        };
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(560.0, 80.0))),
                ..Default::default()
            },
            |ui| app.device_menu(ui, &net),
        );
        output.textures_delta.clear();
        let texts: Vec<_> = output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) => Some(text.galley.job.text.clone()),
                _ => None,
            })
            .collect();
        assert!(
            texts
                .iter()
                .any(|text| text.contains("workshop") && text.contains("Hosting · ready")),
            "closed Device menu should show name and hosting state; texts: {texts:?}"
        );
    }

    #[test]
    fn no_devices_yet_explains_tailscale_and_refresh() {
        let blank = || Network {
            me: None,
            error: None,
            shields_up: false,
            devices: Arc::default(),
            lan_pairings: Arc::default(),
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
            lan_pairings: Arc::default(),
            refreshing: false,
            probe_port: None,
        };
        let mut render = |events| {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(
                        egui::Pos2::ZERO,
                        vec2(RAIL_WIDTH, 120.0),
                    )),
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
            lan_pairings: Arc::default(),
            refreshing: false,
            probe_port: None,
        };
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(
                    egui::Pos2::ZERO,
                    vec2(RAIL_WIDTH, 80.0),
                )),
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

    #[test]
    fn sidebar_update_targets_its_row_without_selecting_it() {
        let ctx = egui::Context::default();
        let mut app = Gui::new(&eframe::CreationContext::_new_kittest(ctx.clone())).unwrap();
        app.selection.device = "selected".into();
        let (endpoint, _) = app
            .rt
            .block_on(async { crate::net::test_server("127.0.0.1:0".parse().unwrap()).unwrap() });
        let addr = endpoint.local_addr().unwrap();
        app.remote_port = addr.port();
        let server = app.rt.spawn(async move {
            let conn = endpoint.accept().await.unwrap().await.unwrap();
            let (mut send, mut recv) = conn.accept_bi().await.unwrap();
            let hello = crate::proto::read_msg::<crate::proto::Hello>(&mut recv)
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(hello.request, crate::proto::Request::Update));
            let reply = crate::proto::Reply::Updated(Some("cafed00d".into()));
            crate::proto::write_msg(&mut send, &reply).await.unwrap();
            send.finish().unwrap();
            let _ = send.stopped().await;
        });
        let device = Device {
            node: Node {
                host_name: "workshop".into(),
                tailscale_ips: vec![addr.ip()],
                online: true,
                ..Node::default()
            },
            app: AppState::Ready,
            lan: None,
            commit: None,
            can_update: true,
            displays: crate::proto::HostDisplays::default(),
            choose_monitor: false,
        };

        let mut button = egui::Pos2::ZERO;
        for pressed in [None, Some(true), Some(false)] {
            let events = pressed.map_or_else(Vec::new, |pressed| {
                vec![
                    egui::Event::PointerMoved(button),
                    egui::Event::PointerButton {
                        pos: button,
                        button: egui::PointerButton::Primary,
                        pressed,
                        modifiers: Default::default(),
                    },
                ]
            });
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(
                        egui::Pos2::ZERO,
                        vec2(RAIL_WIDTH, 120.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ui| {
                    button = pos2(ui.max_rect().right() - 37.0, ui.cursor().top() + 21.0);
                    app.device_row(ui, &device, Some(addr.port()));
                },
            );
            output.textures_delta.clear();
        }
        assert_eq!(app.selection.device, "selected");
        assert_eq!(app.remote_updates.len(), 1);
        assert_eq!(app.remote_updates[0].addr, addr);

        app.rt.block_on(async {
            tokio::time::timeout(Duration::from_secs(5), server)
                .await
                .unwrap()
                .unwrap();
        });
        // Wait for the request's task to pass the reply back to the launcher.
        let deadline = std::time::Instant::now() + Duration::from_secs(1);
        while !app.remote_updates.is_empty() && std::time::Instant::now() < deadline {
            app.poll_remote_updates();
            std::thread::yield_now();
        }
        assert!(
            app.log
                .lock()
                .unwrap()
                .iter()
                .any(|line| line == "workshop: installed Computer Link cafed00")
        );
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

    #[test]
    fn all_screens_fit_all_form_factors_without_overlap_or_id_clashes() {
        let form_factors: &[(&str, [f32; 2])] = &[
            ("min_window", [560.0, 420.0]),
            ("small_folded", [800.0, 600.0]),
            ("narrow_sidebar", [900.0, 600.0]),
            ("compact_laptop", [1024.0, 768.0]),
            ("rbn_laptop_150pct", [1280.0, 720.0]),
            ("laptop_1366", [1366.0, 768.0]),
            ("desktop_1080p", [1920.0, 1080.0]),
        ];

        let me: Node = serde_json::from_value(serde_json::json!({
            "HostName": "rbn",
            "OS": "windows",
            "Online": true,
            "TailscaleIPs": ["100.126.31.26"]
        }))
        .unwrap();
        let peer: Node = serde_json::from_value(serde_json::json!({
            "HostName": "wong2014-ms-7d14",
            "OS": "linux",
            "Online": true,
            "TailscaleIPs": ["100.86.235.83"]
        }))
        .unwrap();

        for &(label, size) in form_factors {
            let ctx = egui::Context::default();
            theme::apply(&ctx);
            let mut app = Gui::new(&eframe::CreationContext::_new_kittest(ctx.clone())).unwrap();
            {
                let mut t = app.tailnet.lock().unwrap();
                t.me = Some(me.clone());
                t.port = Some(app.remote_port);
                t.devices = vec![
                    Device {
                        node: me.clone(),
                        app: AppState::Ready,
                        lan: None,
                        commit: Some("10f91a2".into()),
                        can_update: false,
                        displays: crate::proto::HostDisplays::default(),
                        choose_monitor: true,
                    },
                    Device {
                        node: peer.clone(),
                        app: AppState::Busy,
                        lan: None,
                        commit: Some("10f91a2".into()),
                        can_update: true,
                        displays: crate::proto::HostDisplays::default(),
                        choose_monitor: true,
                    },
                ]
                .into();
            }
            app.selection.device = "wong2014-ms-7d14".into();
            let viewport = Rect::from_min_size(egui::Pos2::ZERO, Vec2::from(size));

            let run_screen = |app: &mut Gui, screen_name: &str, frames: usize| {
                let mut last_output = egui::FullOutput::default();
                for _ in 0..frames {
                    last_output = ctx.run_ui(
                        egui::RawInput {
                            screen_rect: Some(viewport),
                            ..Default::default()
                        },
                        |ui| app.show_with_xid(ui, None),
                    );
                    last_output.textures_delta.clear();
                }
                for clipped in &last_output.shapes {
                    if let egui::Shape::Text(text) = &clipped.shape {
                        assert!(
                            !text.galley.job.text.contains("Second use of widget ID"),
                            "[{label} / {screen_name}] duplicate widget ID: {}",
                            text.galley.job.text
                        );
                    }
                    if clipped.clip_rect.is_positive() {
                        assert!(
                            clipped.clip_rect.right() <= viewport.right() + 2.0
                                && clipped.clip_rect.bottom() <= viewport.bottom() + 2.0,
                            "[{label} / {screen_name}] clipped rect {:?} overflowed viewport {:?}",
                            clipped.clip_rect,
                            viewport
                        );
                    }
                }
                last_output
            };

            // 1. Main workspace across all 5 Screen tabs.
            for (tab_name, tab_mode) in [
                ("preview", screen::ScreenMode::Preview),
                ("transfers", screen::ScreenMode::Transfers),
                ("choose_monitor", screen::ScreenMode::ChooseMonitor),
                ("agents", screen::ScreenMode::Agents),
                ("renders", screen::ScreenMode::Renders),
            ] {
                app.set_screen_mode_for("wong2014-ms-7d14", tab_mode);
                let output = run_screen(&mut app, tab_name, 4);

                // In split-dashboard form factors, verify workspace never paints over Hardware.
                if size[0] >= SIDEBAR_FROM && (size[0] - RAIL_WIDTH - 28.0) >= DASHBOARD_SPLIT_FROM
                {
                    let hw_label_left = output.shapes.iter().find_map(|c| {
                        if let egui::Shape::Text(t) = &c.shape
                            && t.galley.job.text == "Hardware"
                        {
                            Some(t.pos.x)
                        } else {
                            None
                        }
                    });
                    if let Some(hw_left) = hw_label_left {
                        for clipped in &output.shapes {
                            if let egui::Shape::Text(t) = &clipped.shape
                                && matches!(
                                    t.galley.job.text.as_str(),
                                    "Connect over"
                                        | "Local Wi-Fi (no Tailscale)"
                                        | "Tailscale only"
                                        | "Preview"
                                        | "Transfers"
                                        | "Choose Monitor"
                                        | "Agents"
                                        | "Renders"
                                )
                            {
                                let visible_right =
                                    (t.pos.x + t.galley.size().x).min(clipped.clip_rect.right());
                                assert!(
                                    visible_right < hw_left - 4.0,
                                    "[{label} / {tab_name}] workspace text '{}' (right={visible_right}) overlapped Hardware panel (left={hw_left})",
                                    t.galley.job.text
                                );
                            }
                        }
                    }
                }
            }

            // 2. Settings full-page view.
            app.settings_open = true;
            run_screen(&mut app, "settings", 3);
            app.settings_open = false;

            // 3. Terminal view.
            app.terminal.open = true;
            run_screen(&mut app, "terminal", 3);
            app.terminal.open = false;

            // 4. Floating dialogs (Power, Phone).
            app.open_power_dialog("wong2014-ms-7d14".into(), None);
            run_screen(&mut app, "power_modal", 3);
            app.power_dialog = None;

            app.phone_panel = Some(Default::default());
            run_screen(&mut app, "phone_modal", 3);
            app.phone_panel = None;

            app.open_remote_folder_picker_for_test(
                "wong2014-ms-7d14".into(),
                crate::proto::FolderList {
                    path: r"D:\".into(),
                    parent: None,
                    folders: vec!["Backups".into(), "Games".into()],
                    places: vec![
                        r"C:\Users\wong".into(),
                        r"C:\Users\wong\Downloads".into(),
                        r"C:\".into(),
                        r"D:\".into(),
                    ],
                },
            );
            run_screen(&mut app, "remote_folder_picker", 3);
            app.remote_folder_picker = None;

            // Dropping the runtime waits for the reads each screen started,
            // which takes seconds on Windows.
            let Gui { rt, .. } = app;
            rt.shutdown_background();
        }
    }
}
