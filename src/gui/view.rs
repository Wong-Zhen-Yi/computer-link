//! The launcher window: device sidebar, the selected device's connection
//! controls and screen (`screen`), outgoing sessions and the activity bar.

use std::net::SocketAddr;
use std::sync::Arc;

use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, CursorIcon, Layout, Margin, Rect, RichText, Role,
    Sense, Shape, Stroke, Ui, Vec2, WidgetInfo, pos2, vec2,
};

use super::syncing::SyncDialog;

// PROTOTYPE, throwaway: File transfers card variants.
#[path = "transfers_prototype.rs"]
mod transfers_prototype;
use super::widgets::{self, Button, Icon, Kind};
use super::{
    AppState, Device, Gui, LOCAL_NETWORK_LABEL, LoadWatch, Pick, SendItemPreview, Session, backups,
    screen, terminal, theme,
};
use crate::lan::Route;
use crate::profile::Profile;
use crate::proto::HostLoad;
use crate::sync::SendItemStatus;
use crate::tailnet::{self, Node};
use crate::{hosting, load, media, traffic};

const RAIL_WIDTH: f32 = 292.0;
/// Narrower than this, the sidebar folds into the main column.
const SIDEBAR_FROM: f32 = 820.0;
/// Minimum workspace width for the screen and terminal to sit side by side.
const TERMINAL_SPLIT_FROM: f32 = 940.0;
/// The terminal sidebar's narrowest width, gap included.
const TERMINAL_MIN_WIDTH: f32 = 300.0;
/// Room the terminal sidebar always leaves for the screen beside it.
const TERMINAL_MIN_SCREEN: f32 = 360.0;
const GAP: f32 = 14.0;
const SESSION_ROW: f32 = 52.0;
const TRANSFER_ROW: f32 = 66.0;
const QUEUED_FILE_ROW: f32 = 42.0;
/// The device filter's id, so the list's arrow keys know when it has focus.
const FILTER: &str = "device_filter";
/// Whether `hosting::startup_status` says Host at sign-in is on but its
/// startup entry is missing, which turning the switch on fixes.
#[cfg(any(target_os = "linux", windows))]
fn unregistered(status: &str) -> bool {
    cfg!(target_os = "linux") && status == "Run cl config to register startup"
}
/// The session window's shortcuts, as keys and what they do.
const KEYS: [(&str, &str); 4] = [
    ("Ctrl+Alt+G", "mouse"),
    ("Ctrl+Alt+F", "fullscreen"),
    ("Ctrl+Alt+M", "mute"),
    ("Ctrl+Alt+Q", "disconnect"),
];
const SHORTCUTS: &str = "In the session window: Ctrl+Alt+G captures or releases the mouse, \
                         Ctrl+Alt+F toggles fullscreen, Ctrl+Alt+M mutes and Ctrl+Alt+Q \
                         disconnects";

/// A snapshot of what Tailscale last reported, taken once per frame.
struct Network {
    me: Option<Node>,
    error: Option<String>,
    shields_up: bool,
    devices: Arc<Vec<Device>>,
    refreshing: bool,
    probe_port: Option<u16>,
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

/// The commit a hosting device runs, in amber when it isn't this build's.
fn build_label(ui: &mut Ui, device: &Device) {
    use crate::update;
    if !matches!(device.app, AppState::Ready | AppState::Busy) {
        return;
    }
    let ours = update::commit().map_or("an unknown commit", update::short);
    let (text, color, hover) = match device.commit.as_deref() {
        Some(theirs) if update::differs(Some(theirs)) => (
            format!("Runs {}", update::short(theirs)),
            theme::AMBER,
            format!(
                "This computer runs {ours}. Computer Link checks GitHub when versions differ: \
                 Update to … appears at the top when this computer is behind, and the other \
                 computer updates itself the same way when it is."
            ),
        ),
        Some(theirs) => (
            format!("Runs {}", update::short(theirs)),
            theme::MUTED,
            format!("The same commit as this computer ({theirs})"),
        ),
        // Without this build's commit there is nothing to compare it with.
        None if update::commit().is_none() => return,
        None => (
            "Older version".to_owned(),
            theme::AMBER,
            format!(
                "Its Computer Link doesn't report its commit, so it predates this computer's \
                 {ours}. Update Computer Link on it."
            ),
        ),
    };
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

/// `60 fps, 12.4 Mbit/s, round trip 14.0 ms, …` as values with their units.
fn stream_stats(line: &str) -> Vec<(&str, &'static str)> {
    line.split(", ")
        .filter_map(|part| {
            if let Some(fps) = part.strip_suffix(" fps") {
                Some((fps, "fps"))
            } else if let Some(rate) = part.strip_suffix(" Mbit/s") {
                Some((rate, "Mbit/s"))
            } else {
                let delay = part.strip_prefix("round trip ")?.strip_suffix(" ms")?;
                Some((delay, "ms"))
            }
        })
        .collect()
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

impl Gui {
    pub(super) fn show(&mut self, ui: &mut Ui, _frame: &eframe::Frame) {
        let ctx = ui.ctx().clone();
        let net = {
            let t = self.tailnet.lock().unwrap();
            Network {
                me: t.me.clone(),
                error: t.error.clone(),
                shields_up: t.shields_up,
                devices: t.devices.clone(),
                refreshing: t.refreshing,
                probe_port: t.port,
            }
        };

        self.header(ui, &net);
        self.terminal.poll_hidden(ui);
        self.activity_bar(ui);
        self.take_dropped_files(&ctx);

        // Start on a device that can be connected to, once one is known.
        if self.selection.device.is_empty() {
            let checking = net.devices.iter().any(|d| d.app == AppState::Checking);
            let first = net
                .devices
                .iter()
                .find(|d| d.app == AppState::Ready)
                .or_else(|| net.devices.first().filter(|_| !checking));
            if let Some(first) = first {
                self.select_device(first.node.short_name(), false);
            }
        }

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

        let me = net
            .me
            .as_ref()
            .map(|m| m.short_name())
            .unwrap_or("This computer");
        let host_transfers = self.active_host_transfers();
        let selected_target = self.selection.device.clone();
        let can_share = self.selected_can_share(&net);
        self.sync_send_preview(&ctx, &selected_target, can_share);

        let wide = ui.available_width() >= SIDEBAR_FROM;
        if wide {
            self.sidebar(ui, &net);
        }
        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(theme::BG)
                    .inner_margin(Margin::symmetric(20, 16)),
            )
            .show(ui, |ui| {
                if self.two_pane.is_some() {
                    self.show_two_pane(ui, me);
                    return;
                }
                if self.terminal.open {
                    let target = (!self.manual_target)
                        .then_some(self.selection.device.as_str())
                        .and_then(|name| net.devices.iter().find(|d| d.node.short_name() == name))
                        .map(|d| &d.node);
                    let width = ui.available_width();
                    if self.terminal.expanded {
                        self.terminal.show(ui, target);
                        return;
                    }
                    if width < TERMINAL_SPLIT_FROM {
                        self.right_stack(ui, me, can_share, &host_transfers, target);
                        return;
                    }
                    // Wide enough for a full-width shell when there's room,
                    // and the user can drag it wider or narrower from there.
                    let comfortable = self
                        .terminal
                        .width_for(ui.ctx(), terminal::COMFORTABLE_COLUMNS)
                        + GAP;
                    let widest = width - TERMINAL_MIN_SCREEN;
                    let default = comfortable.min(width * 0.5).max(TERMINAL_MIN_WIDTH);
                    // egui saves the width the user drags it to. Not under
                    // "terminal_pane", where the old fixed-width panel saved
                    // a narrow one.
                    egui::Panel::right("terminal_sidebar")
                        .resizable(true)
                        .default_size(default)
                        .size_range(TERMINAL_MIN_WIDTH..=widest)
                        .frame(egui::Frame::new().outer_margin(Margin {
                            left: GAP as i8,
                            ..Margin::ZERO
                        }))
                        .show(ui, |ui| {
                            self.right_stack(ui, me, can_share, &host_transfers, target)
                        });
                }
                egui::ScrollArea::vertical()
                    .id_salt("workspace")
                    .auto_shrink(false)
                    .show(ui, |ui| {
                        self.workspace(ui, &net, me, &host_transfers, wide, launcher_xid)
                    });
            });

        if self.host_settings {
            self.host_settings_window(&ctx);
        }
        // Before the folder browser, which opens over it.
        self.sync_window(&ctx, me);
        self.folder_window(&ctx, me);
        self.setup_window(&ctx);
        if self.tailscale.show(self.rt.handle(), &ctx) {
            self.refresh(ctx.clone(), true);
        }
        #[cfg(any(target_os = "linux", windows))]
        self.internet_sharing.show(&ctx);
        self.power_window(&ctx);
        self.phone_window(&ctx, net.me.as_ref());
    }

    fn header(&mut self, ui: &mut Ui, net: &Network) {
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
                    // The narrowest windows keep the room for the link rates.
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
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let open = self.terminal.open;
                        let toggle = Button::new("Terminal")
                            .icon(Icon::Terminal)
                            .kind(if open { Kind::Outline } else { Kind::Normal })
                            .height(28.0);
                        let toggle = ui.add(toggle);
                        toggle.widget_info(|| {
                            WidgetInfo::selected(Role::Button, true, open, "Terminal")
                        });
                        if toggle
                            .on_hover_text(if open {
                                "Hide terminal sidebar"
                            } else {
                                "Show terminal sidebar"
                            })
                            .clicked()
                        {
                            self.terminal.toggle(ui.ctx());
                        }
                        self.app_menu(ui);
                        // Narrower, the link chips' rates need the room.
                        let refresh = if width >= 1000.0 {
                            Button::new("Refresh").icon(Icon::Refresh).kind(Kind::Ghost)
                        } else {
                            Button::icon_only(Icon::Refresh, "Refresh")
                        };
                        if ui.add_enabled(!net.refreshing, refresh).clicked() {
                            self.refresh(ui.ctx().clone(), true);
                        }
                        if net.refreshing {
                            ui.add(egui::Spinner::new().size(14.0));
                        }
                        if tailscale_chip(ui, net, width) {
                            self.tailscale.open(self.rt.handle(), ui.ctx());
                        }
                        for medium in [traffic::Medium::WiFi, traffic::Medium::Ethernet] {
                            link_chip(ui, medium, &self.meter, &self.links, width);
                        }
                    });
                });
            });
    }

    /// Setup, restart and uninstall: what `cl config`, `cl restart` and
    /// `cl uninstall` do in a terminal.
    fn app_menu(&mut self, ui: &mut Ui) {
        let idle = self.idle_for_restart();
        let button = Button::icon_only(Icon::Gear, "Setup and app options").height(26.0);
        let response = ui.add(button);
        let mut setup = false;
        let mut tailscale = false;
        let mut restart = false;
        egui::Popup::menu(&response).show(|ui| {
            ui.set_min_width(220.0);
            if ui
                .button("Setup and diagnostics…")
                .on_hover_text("Check what Computer Link needs here, and fix what is missing")
                .clicked()
            {
                setup = true;
            }
            if ui
                .button("Tailscale…")
                .on_hover_text(
                    "Connect, sign in, or change Tailscale settings via the Tailscale CLI",
                )
                .clicked()
            {
                tailscale = true;
            }
            #[cfg(any(target_os = "linux", windows))]
            if self.launcher.is_some() && ui.button("Internet sharing…").clicked() {
                self.internet_sharing.open(ui.ctx());
            }
            #[cfg(any(target_os = "linux", windows))]
            if ui
                .button("Uninstall…")
                .on_hover_text("Remove Computer Link from this account")
                .clicked()
            {
                setup = true;
                self.setup_uninstall();
            }
            // Only the launcher can restart itself.
            if self.launcher.is_some() {
                ui.separator();
                if ui
                    .add_enabled(idle, egui::Button::new("Restart Computer Link"))
                    .on_disabled_hover_text(
                        "Stop the open sessions and backups first. Restarting would end them",
                    )
                    .clicked()
                {
                    restart = true;
                }
            }
        });
        if setup {
            self.open_setup(ui.ctx());
        }
        if tailscale {
            self.tailscale.open(self.rt.handle(), ui.ctx());
        }
        if restart {
            self.restart_app();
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
                if self.show_log {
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
                    widgets::rule(ui);
                }
                let width = ui.available_width();
                ui.allocate_ui_with_layout(
                    vec2(width, 26.0),
                    Layout::right_to_left(Align::Center),
                    |ui| {
                        ui.checkbox(
                            &mut self.debug_logs,
                            RichText::new("Debug logs for new sessions")
                                .small()
                                .color(theme::MUTED),
                        );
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
                                    Button::icon_only(Icon::Close, "Dismiss").height(22.0);
                                if ui.add(dismiss).clicked() {
                                    self.notice = None;
                                }
                                let text = RichText::new(headline(&notice)).color(theme::RED);
                                ui.add(egui::Label::new(text).truncate())
                                    .on_hover_text(notice);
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
            });
    }

    fn take_dropped_files(&mut self, ctx: &egui::Context) {
        for file in ctx.input(|i| i.raw.dropped_files.clone()) {
            // Folders are synced when sent.
            let path = file.path().to_path_buf();
            if !self.outgoing.contains(&path) {
                self.outgoing.push(path);
            }
        }
    }

    fn sidebar(&mut self, ui: &mut Ui, net: &Network) {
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
                    .show(ui, |ui| {
                        egui::ScrollArea::vertical()
                            .id_salt("device_list")
                            .auto_shrink(false)
                            .show(ui, |ui| {
                                self.device_list(ui, net);
                                if !pinned {
                                    ui.add_space(12.0);
                                    self.local_controls(ui);
                                }
                            });
                    });
            });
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
                    ui.set_height(20.0);
                    widgets::icon(ui, Icon::Search, 15.0, theme::FAINT);
                    let width = ui.available_width() - 56.0;
                    let search = ui.add(
                        egui::TextEdit::singleline(&mut self.filter)
                            .id(egui::Id::unique(FILTER))
                            .hint_text("Filter devices")
                            .frame(egui::Frame::NONE)
                            .margin(Margin::ZERO)
                            .min_size(vec2(0.0, 20.0))
                            .align(egui::Align2::LEFT_CENTER)
                            .desired_width(width),
                    );
                    widgets::key(ui, "Ctrl K");
                    if !self.terminal.has_focus(ui.ctx())
                        && ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::K))
                    {
                        search.request_focus();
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

    /// Up and Down move the selection through the list while nothing else
    /// is typed into. Enter in the filter selects the first match, or
    /// connects to the selected device once it is selected and ready.
    fn list_keys(&mut self, ui: &mut Ui, net: &Network, filter_enter: bool) {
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
                    self.connect(ui.ctx(), name.clone(), name);
                }
                Some(_) => {}
                None => self.select_device(order[0].node.short_name(), false),
            }
            return;
        }
        let focus = ui.memory(|m| m.focused());
        if focus.is_some() && focus != Some(egui::Id::unique(FILTER)) {
            return;
        }
        // The arrows belong to an open dialog or dropdown, not the list behind it.
        if ui.memory(|m| m.top_modal_layer().is_some()) || egui::Popup::is_any_open(ui.ctx()) {
            return;
        }
        let (down, up) = ui.input(|i| {
            (
                i.key_pressed(egui::Key::ArrowDown),
                i.key_pressed(egui::Key::ArrowUp),
            )
        });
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
        // The filter box is in the sidebar, so it doesn't apply here.
        let groups = self.listed(net, "");
        let current = if self.selection.device.is_empty() {
            "Select a device".to_owned()
        } else {
            self.selection.device.clone()
        };
        let mut chosen = None;
        ui.horizontal(|ui| {
            ui.label(RichText::new("Device").color(theme::MUTED));
            egui::ComboBox::from_id_salt("device_menu")
                .selected_text(RichText::new(current).font(theme::semibold(13.0)))
                .width((ui.available_width() - 8.0).min(360.0))
                .show_ui(ui, |ui| {
                    if groups.is_empty() {
                        ui.label(RichText::new("No devices yet").color(theme::FAINT));
                    }
                    for device in groups.iter().flat_map(|(_, rows)| rows) {
                        let name = device.node.short_name();
                        let (label, color, _) =
                            state_style(device.state(self.remote_port, net.probe_port));
                        let selected = !self.manual_target && self.selection.device == name;
                        let mut job = egui::text::LayoutJob::default();
                        let format = |color| egui::TextFormat::simple(theme::regular(13.0), color);
                        job.append(name, 0.0, format(theme::TEXT));
                        job.append(&format!("  {label}"), 0.0, format(color));
                        if ui.selectable_label(selected, job).clicked() {
                            chosen = Some(name.to_owned());
                        }
                    }
                });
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
            } else if net.error.is_some() {
                "Devices appear here once Tailscale is connected."
            } else if net.refreshing {
                "Looking for devices…"
            } else {
                "No other computers signed in to your tailnet yet."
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
        widgets::text(
            painter,
            pos2(x, rect.center().y - 8.0),
            Align2::LEFT_CENTER,
            name,
            theme::semibold(13.0),
            if offline { theme::MUTED } else { theme::TEXT },
            width,
        );
        let os = os_name(&node.os);
        let detail_pos = pos2(x, rect.center().y + 9.0);
        if let Some(route) = device.lan {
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
            );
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
            );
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
                widgets::place(ui, update_rect, egui::Spinner::new().size(14.0))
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
        let hover = match state {
            AppState::Refused(why) => format!("{address}\n{why}"),
            _ if device.lan.is_some() => format!(
                "{address}\n{label} over the local network. Tailscale can't reach it, \
                 so this uses the pairing saved the last time both were on Tailscale"
            ),
            _ => format!("{address}\n{label}"),
        };
        response.on_hover_text(hover);
    }

    /// Selects a computer by name or IP, for one that is not in the list.
    fn manual_address(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            let select = Button::new("Open");
            let width = ui.available_width() - select.width(ui) - ui.spacing().item_spacing.x;
            let edit = ui.add(
                egui::TextEdit::singleline(&mut self.address)
                    .hint_text("Tailscale name or 100.x.y.z")
                    .margin(Margin::symmetric(8, 6))
                    .desired_width(width.min(260.0) - 16.0),
            );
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
        #[cfg(any(target_os = "linux", windows))]
        let hosting = self.host.active();
        #[cfg(any(target_os = "linux", windows))]
        let changing = self.host_job.is_some();
        widgets::surface().inner_margin(12.0).show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("THIS COMPUTER")
                        .font(theme::semibold(11.0))
                        .color(theme::FAINT),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let settings = Button::icon_only(Icon::Gear, "Settings").height(24.0);
                    if ui.add(settings).clicked() {
                        self.host_settings = true;
                    }
                });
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
            // Linux and Windows have a background host whose state the launcher can read.
            if cfg!(any(target_os = "linux", windows)) {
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
                #[cfg(not(any(target_os = "linux", windows)))]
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
            #[cfg(any(target_os = "linux", windows))]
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
                #[cfg(any(target_os = "linux", windows))]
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
                let pair = Button::new("Pair phone").kind(Kind::Ghost);
                if ui
                    .add(pair)
                    .on_hover_text("Control sleep, wake, restart and shutdown from your phone")
                    .clicked()
                {
                    self.phone_pairing = Some(Default::default());
                }
            });
        });
    }

    fn selected_can_share(&self, net: &Network) -> bool {
        let target = self.selection.device.as_str();
        let manual = self.manual_target && !target.is_empty();
        if manual {
            return true;
        }
        net.probe_port == Some(self.remote_port)
            && net
                .devices
                .iter()
                .find(|d| d.node.short_name() == target)
                .map(|d| d.state(self.remote_port, net.probe_port))
                .is_some_and(|s| matches!(s, AppState::Ready | AppState::Busy))
    }

    fn right_stack(
        &mut self,
        ui: &mut Ui,
        me: &str,
        available: bool,
        host_transfers: &[crate::transfer::ActiveTransfer],
        target: Option<&Node>,
    ) {
        ui.scope(|ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            let half = ((ui.available_height() - GAP) * 0.5).max(160.0);
            self.transfers_card(ui, me, available, host_transfers, Some(half));
            ui.add_space(GAP);
            self.terminal.show(ui, target);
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
            // Without the sidebar, a menu switches devices and the rest of
            // the sidebar folds away.
            self.device_menu(ui, net);
            egui::CollapsingHeader::new("Typed address and this computer").show(ui, |ui| {
                self.manual_address(ui);
                self.host_card(ui);
            });
            ui.add_space(GAP - ui.spacing().item_spacing.y);
        }

        let target = self.selection.device.clone();
        let manual = self.manual_target && !target.is_empty();
        let device = net
            .devices
            .iter()
            .find(|d| !manual && d.node.short_name() == target);
        let state = device.map(|d| d.state(self.remote_port, net.probe_port));
        // Connecting to a busy host takes its desktop over from the viewer there.
        let can_connect = manual || matches!(state, Some(AppState::Ready | AppState::Busy));
        let can_share = manual
            || (net.probe_port == Some(self.remote_port)
                && matches!(state, Some(AppState::Ready | AppState::Busy)));

        let watched = can_share && !target.is_empty();
        let load = self.follow_load(ui.ctx(), watched.then_some(target.as_str()));
        self.connection_card(ui, device, state, can_connect, load);
        ui.add_space(GAP - ui.spacing().item_spacing.y);

        // The screen takes whatever the backups, transfers and sessions lists leave.
        let show_transfers_here = !self.terminal.open;
        let desktop_sessions = self.sessions.iter().filter(|s| !s.is_transfer()).count();
        let transfer_sessions = self.sessions.len() - desktop_sessions;
        let sessions = if desktop_sessions == 0 {
            0.0
        } else {
            43.0 + desktop_sessions.min(4) as f32 * (SESSION_ROW + 1.0) + GAP
        };
        let transfers = if !show_transfers_here {
            0.0
        } else {
            let queued = self.outgoing.len().min(4) as f32 * (QUEUED_FILE_ROW + 1.0);
            let active = transfer_sessions + host_transfers.len();
            let active_h = if active == 0 {
                0.0
            } else {
                active.min(4) as f32 * (TRANSFER_ROW + 1.0) + 1.0
            };
            43.0 + 114.0 + queued + active_h + GAP
        };
        let backups = match self.backups.list.len() {
            0 => 0.0,
            n => 43.0 + n.min(4) as f32 * (backups::ROW + 1.0) + GAP,
        };
        // Without a picture to show, the card only needs room for why.
        let height = if can_share {
            (ui.available_height() - sessions - transfers - backups).max(240.0)
        } else {
            screen::compact_height()
        };
        let why = match state {
            _ if target.is_empty() => "Select a device to see its screen".to_owned(),
            Some(AppState::Offline) => format!("{target} is offline"),
            Some(AppState::Checking) => format!("Checking whether {target} is hosting…"),
            Some(AppState::Refused(why)) => why.clone(),
            Some(AppState::NotHosting) => {
                format!("{target} isn't hosting, so its screen can't be shown")
            }
            _ => format!("{target} isn't hosting on port {}", self.remote_port),
        };
        let busy = matches!(state, Some(AppState::Busy));
        self.screen_card(ui, can_share, can_connect, busy, height, &why);
        if !self.backups.list.is_empty() {
            ui.add_space(GAP - ui.spacing().item_spacing.y);
            self.backups_card(ui);
        }
        if show_transfers_here {
            ui.add_space(GAP - ui.spacing().item_spacing.y);
            self.transfers_card(ui, me, can_share, host_transfers, None);
        }
        if desktop_sessions > 0 {
            ui.add_space(GAP - ui.spacing().item_spacing.y);
            self.sessions_card(ui, launcher_xid);
        }
    }

    fn connection_card(
        &mut self,
        ui: &mut Ui,
        device: Option<&Device>,
        state: Option<&AppState>,
        ready: bool,
        load: Option<HostLoad>,
    ) {
        let target = self.selection.device.clone();
        let manual = self.manual_target && !target.is_empty();
        widgets::surface()
            .inner_margin(Margin::symmetric(18, 14))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                device_summary(ui, &target, manual, device, state, load);
                ui.add_space(4.0);
                widgets::rule(ui);
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    ui.set_row_height(38.0);
                    ui.spacing_mut().item_spacing = vec2(10.0, 8.0);
                    let offline = matches!(state, Some(AppState::Offline));
                    if offline && !manual && self.can_wake(&target, device) {
                        // Waking is the only thing an offline computer can do.
                        let wake = Button::new("Wake").kind(Kind::Primary).height(38.0);
                        if ui
                            .add(wake)
                            .on_hover_text("Send the Wake-on-LAN packet saved under Power…")
                            .clicked()
                        {
                            self.wake_device(target.clone(), device);
                        }
                    } else {
                        let busy = matches!(state, Some(AppState::Busy));
                        let label = if busy { "Take over" } else { "Connect" };
                        let connect = Button::new(label)
                            .icon(Icon::Arrow)
                            .kind(Kind::Primary)
                            .height(38.0);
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
                        let hover = if busy {
                            "Another computer is in a session on this desktop. Connecting ends \
                             that session"
                        } else {
                            SHORTCUTS
                        };
                        if ui
                            .add_enabled(ready, connect)
                            .on_hover_text(hover)
                            .on_disabled_hover_text(why)
                            .clicked()
                        {
                            self.connect(ui.ctx(), target.clone(), target.clone());
                        }
                    }
                    if (manual || device.is_some())
                        && ui.add(Button::new("Power…").height(38.0)).clicked()
                    {
                        self.open_power_dialog(target.clone(), device);
                    }
                    ui.add(widgets::switch(&mut self.view_only, "View only"))
                        .on_hover_text("Watch without sending keyboard or mouse input");
                    keep_together(ui, 180.0);
                    ui.label(RichText::new("Mode").color(theme::MUTED))
                        .on_hover_text("Saved per device");
                    let mut mode = self.profile_for(&target);
                    let previous_mode = mode;
                    widgets::segmented(
                        ui,
                        &mut mode,
                        &[
                            (
                                Profile::Work,
                                "Work",
                                "Sharp text and UI clarity, using available bandwidth for clean redraws",
                            ),
                            (
                                Profile::Game,
                                "Game",
                                "Lowest input-to-photon latency, borderless fullscreen with captured relative mouse for 3D games, and game controller forwarding",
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
                    keep_together(ui, 340.0);
                    ui.label(RichText::new("Connect over").color(theme::MUTED))
                        .on_hover_text("Shared with this device, which uses it to connect back");
                    let route = self.route;
                    widgets::segmented(
                        ui,
                        &mut self.route,
                        &[
                            (
                                Route::Auto,
                                "Auto",
                                "Stream over your LAN when both computers share a subnet, \
                                 otherwise over Tailscale",
                            ),
                            (
                                Route::Lan,
                                "LAN only",
                                "Stream over your LAN. Fails instead of using Tailscale",
                            ),
                            (
                                Route::Tailscale,
                                "Tailscale only",
                                "Always stream through Tailscale",
                            ),
                        ],
                    );
                    if self.route != route {
                        self.choose_route(ui.ctx());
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
                        ui.horizontal_wrapped(|ui| {
                            ui.spacing_mut().item_spacing.x = 10.0;
                            port_setting(ui, "Remote port", &mut self.remote_port);
                            let decoders =
                                self.capabilities.as_ref().map_or(&[][..], |c| &c.decoders);
                            keep_together(ui, 260.0);
                            codec_setting(ui, "Decoder", &mut self.decoder, decoders);
                        });
                    });
            });
    }

    fn transfers_card(
        &mut self,
        ui: &mut Ui,
        me: &str,
        available: bool,
        host_transfers: &[crate::transfer::ActiveTransfer],
        height: Option<f32>,
    ) {
        if transfers_prototype::active() {
            return self.transfers_prototype(ui, me, available, host_transfers, height);
        }
        let target = self.selection.device.clone();
        let chosen = self.send_folders.get(&target).cloned();
        let dest_label = chosen
            .as_deref()
            .unwrap_or("received-files folder (default)");
        let dest_short = chosen.as_deref().unwrap_or("received-files folder");
        let folders = self.outgoing.iter().filter(|p| p.is_dir()).count();
        let mut dismiss = None;
        let mut open_sync = false;
        let mut backup_every = None;
        let mut get_files = false;
        let mut open_two_pane = false;
        let mut open_local_path: Option<std::path::PathBuf> = None;
        let mut pick_received = false;
        let mut reset_received = false;

        widgets::card(ui, height, |ui| {
            let transfer_sessions = self.sessions.iter().filter(|s| s.is_transfer()).count();
            let active_count = transfer_sessions + host_transfers.len();
            widgets::card_header(
                ui,
                Some(Icon::Upload),
                "File transfers",
                |ui| {
                    let more = Button::new("More…").kind(Kind::Ghost).height(26.0);
                    let response = ui
                        .add_enabled(!target.is_empty(), more)
                        .on_hover_text("Folder sync and scheduled backups");
                    egui::Popup::menu(&response).show(|ui| {
                        if ui
                            .add_enabled(available, egui::Button::new("Sync a folder…"))
                            .on_hover_text(
                                "Mirror a folder either way, with deleting, watching for \
                                 changes, leaving names out and a preview",
                            )
                            .clicked()
                        {
                            open_sync = true;
                        }
                        // Only the launcher runs scheduled backups.
                        if self.launcher.is_some() {
                            ui.separator();
                            ui.add_enabled_ui(folders > 0, |ui| {
                                ui.menu_button("Back up queued folders", |ui| {
                                    for every in backups::Every::ALL {
                                        if ui.button(every.label()).clicked() {
                                            backup_every = Some(every);
                                        }
                                    }
                                })
                                .response
                                .on_disabled_hover_text(
                                    "Queue a folder first with Add… › Folder… or by dropping \
                                     one here",
                                );
                            });
                        }
                    });
                    let get = Button::new("Get files…").kind(Kind::Ghost).height(26.0);
                    if ui
                        .add_enabled(available && !target.is_empty(), get)
                        .on_hover_text("Browse and download files or folders from this device")
                        .clicked()
                    {
                        get_files = true;
                    }
                    super::files::speed_limit_button(
                        ui,
                        &mut self.transfer_speed_limit_mbps,
                        &mut self.speed_limit_input,
                    );
                },
                |ui| {
                    if active_count > 0 {
                        ui.label(
                            RichText::new(format!("{active_count} active"))
                                .small()
                                .color(theme::ACCENT),
                        );
                    }
                },
            );

            let card_body = |this: &mut Self,
                             ui: &mut Ui,
                             dismiss: &mut Option<usize>,
                             open_two_pane: &mut bool,
                             open_local_path: &mut Option<std::path::PathBuf>,
                             pick_received: &mut bool,
                             reset_received: &mut bool| {
                // Variant C Receiver banner & incoming files list when this host is receiving.
                let incoming_host: Vec<&crate::transfer::ActiveTransfer> = host_transfers
                    .iter()
                    .filter(|t| t.direction == crate::transfer::Direction::Incoming)
                    .collect();
                if !incoming_host.is_empty() {
                    if let Some(dir) = incoming_transfer_banner(ui, &incoming_host) {
                        *open_local_path = Some(dir);
                    }
                    widgets::rule(ui);
                }
                let relevant_recent: Vec<super::RecentReceived> = this
                    .recent_received
                    .iter()
                    .filter(|r| target.is_empty() || r.peer.eq_ignore_ascii_case(&target))
                    .take(4)
                    .cloned()
                    .collect();
                if !incoming_host.is_empty() || !relevant_recent.is_empty() {
                    if let Some(path) = incoming_files_section(ui, &incoming_host, &relevant_recent)
                    {
                        *open_local_path = Some(path);
                    }
                    widgets::rule(ui);
                }

                // Variant C Receiving folder card ("Allow <device> to write to").
                receiving_folder_section(
                    ui,
                    &target,
                    this.settings.received.as_deref(),
                    this.picking.is_some(),
                    pick_received,
                    reset_received,
                );
                widgets::rule(ui);
                // Destination block: clearly shows who is sending, who receives, and which folder.
                egui::Frame::new()
                    .inner_margin(Margin::symmetric(16, 10))
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 6.0;
                        if target.is_empty() {
                            ui.horizontal(|ui| {
                                ui.label(
                                    RichText::new("Select a device to send files")
                                        .color(theme::MUTED),
                                );
                            });
                        } else {
                            let route_hover = format!(
                                "Send from {me} to {target}\nDestination folder on {target}: {dest_short}"
                            );
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                ui.label(RichText::new("Send").small().color(theme::MUTED));
                                ui.label(
                                    RichText::new(me)
                                        .font(theme::semibold(13.0))
                                        .color(theme::TEXT),
                                )
                                .on_hover_text(&route_hover);
                                widgets::icon(ui, Icon::Arrow, 13.0, theme::ACCENT);
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(&target)
                                            .font(theme::semibold(13.0))
                                            .color(theme::TEXT),
                                    )
                                    .truncate(),
                                )
                                .on_hover_text(&route_hover);
                            });

                            let row_width = ui.available_width();
                            ui.allocate_ui_with_layout(
                                vec2(row_width, 26.0),
                                Layout::right_to_left(Align::Center),
                                |ui| {
                                    ui.spacing_mut().item_spacing.x = 6.0;
                                    let choose =
                                        Button::new("Choose…").kind(Kind::Ghost).height(26.0);
                                    if ui
                                        .add_enabled(available, choose)
                                        .on_hover_text("Browse the host's folders")
                                        .clicked()
                                    {
                                        this.choose_folder(ui.ctx(), target.clone());
                                    }
                                    if chosen.is_some()
                                        && ui
                                            .add(
                                                Button::new("Default")
                                                    .kind(Kind::Ghost)
                                                    .height(26.0),
                                            )
                                            .on_hover_text("Use the host's received-files folder")
                                            .clicked()
                                    {
                                        this.send_folders.remove(&target);
                                    }
                                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                        ui.spacing_mut().item_spacing.x = 6.0;
                                        ui.label(
                                            RichText::new("Folder").small().color(theme::MUTED),
                                        );
                                        let color = if chosen.is_some() {
                                            theme::TEXT
                                        } else {
                                            theme::FAINT
                                        };
                                        ui.add(
                                            egui::Label::new(
                                                RichText::new(dest_label).color(color),
                                            )
                                            .truncate(),
                                        )
                                        .on_hover_text(&route_hover);
                                    });
                                },
                            );
                        }
                    });

                // Queued items list: clearly shows each chosen file/folder, its source path,
                // size, and confirmed destination skip status.
                if !this.outgoing.is_empty() {
                    widgets::rule(ui);
                    let mut remove = None;
                    let show_queued =
                        |ui: &mut Ui,
                         outgoing: &[std::path::PathBuf],
                         previews: &std::collections::HashMap<
                            std::path::PathBuf,
                            SendItemPreview,
                        >,
                         remove: &mut Option<usize>| {
                            for (i, path) in outgoing.iter().enumerate() {
                                if i > 0 {
                                    widgets::rule(ui);
                                }
                                if queued_file_row(
                                    ui,
                                    path,
                                    previews.get(path),
                                    me,
                                    &target,
                                    dest_short,
                                ) {
                                    *remove = Some(i);
                                }
                            }
                        };
                    if height.is_none() && this.outgoing.len() > 4 {
                        egui::ScrollArea::vertical()
                            .id_salt("outgoing")
                            .max_height(4.0 * (QUEUED_FILE_ROW + 1.0))
                            .auto_shrink([false, true])
                            .show(ui, |ui| {
                                show_queued(
                                    ui,
                                    &this.outgoing,
                                    &this.send_preview.items,
                                    &mut remove,
                                );
                            });
                    } else {
                        show_queued(ui, &this.outgoing, &this.send_preview.items, &mut remove);
                    }
                    if let Some(i) = remove {
                        this.outgoing.remove(i);
                    }
                }

                // Action bar: selection summary + Clear / Add… / Send.
                widgets::rule(ui);
                egui::Frame::new()
                    .inner_margin(Margin::symmetric(16, 8))
                    .show(ui, |ui| {
                        let width = ui.available_width();
                        let count = this.outgoing.len();
                        let dirs = this.outgoing.iter().filter(|p| p.is_dir()).count();
                        let label = match (count, dirs) {
                            (0, _) => "Send files".to_owned(),
                            (1, 1) => "Send 1 folder".to_owned(),
                            (1, _) => "Send 1 file".to_owned(),
                            (n, 0) => format!("Send {n} files"),
                            (n, f) if n == f => format!("Send {n} folders"),
                            (n, _) => format!("Send {n} items"),
                        };
                        let route_note = match this.route {
                            Route::Auto => "Over your LAN when shared, else Tailscale.",
                            Route::Lan => "Over your LAN only.",
                            Route::Tailscale => "Over Tailscale.",
                        };
                        let send_hover = if target.is_empty() {
                            format!(
                                "{route_note} Existing files are kept. Folders are copied into a \
                                 folder of the same name without deleting anything."
                            )
                        } else {
                            format!(
                                "{me} → {target} ({dest_short})\n{route_note} Existing files are kept. \
                                 Folders are copied into a folder of the same name without deleting anything."
                            )
                        };
                        let disabled_hover = if count == 0 {
                            "Drop files or folders on this window, or choose them with Add…"
                        } else {
                            "Select a hosting device to send files"
                        };
                        let send_kind = if available && count > 0 {
                            Kind::Primary
                        } else {
                            Kind::Outline
                        };
                        let summary_text =
                            queued_summary(&this.outgoing, &this.send_preview.items, &target);

                        ui.allocate_ui_with_layout(
                            vec2(width, 32.0),
                            Layout::right_to_left(Align::Center),
                            |ui| {
                                ui.spacing_mut().item_spacing.x = 6.0;
                                if ui
                                    .add_enabled(
                                        available && count > 0,
                                        Button::new(&label).kind(send_kind),
                                    )
                                    .on_hover_text(send_hover)
                                    .on_disabled_hover_text(disabled_hover)
                                    .clicked()
                                {
                                    this.send_files(ui.ctx(), target.clone(), target.clone());
                                }
                                let add = Button::new("Add…").kind(Kind::Outline);
                                let response = ui
                                    .add_enabled(this.picking.is_none(), add)
                                    .on_hover_text("Choose files or a folder to send");
                                let mut pick = None;
                                egui::Popup::menu(&response).show(|ui| {
                                    if ui.button("Files…").clicked() {
                                        pick = Some(Pick::Files);
                                    }
                                    if ui.button("Folder…").clicked() {
                                        pick = Some(Pick::Folder);
                                    }
                                });
                                if let Some(what) = pick {
                                    this.pick(ui.ctx(), what);
                                }
                                if count > 0
                                    && ui.add(Button::new("Clear").kind(Kind::Ghost)).clicked()
                                {
                                    this.outgoing.clear();
                                    this.send_preview.clear();
                                }
                                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                    let color = if count == 0 {
                                        theme::FAINT
                                    } else {
                                        theme::MUTED
                                    };
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(&summary_text).small().color(color),
                                        )
                                        .truncate(),
                                    )
                                    .on_hover_text(&summary_text);
                                });
                            },
                        );
                    });

                // Active & recent transfers.
                if active_count > 0 {
                    widgets::rule(ui);
                    let mut row_index = 0usize;
                    for (i, session) in this.sessions.iter_mut().enumerate() {
                        if !session.is_transfer() {
                            continue;
                        }
                        if row_index > 0 {
                            widgets::rule(ui);
                        }
                        row_index += 1;
                        if transfer_session_row(ui, session, me) {
                            *dismiss = Some(i);
                        }
                    }
                    for transfer in host_transfers {
                        if transfer.direction == crate::transfer::Direction::Incoming {
                            // Shown in the Variant C incoming banner and files list above.
                            continue;
                        }
                        if row_index > 0 {
                            widgets::rule(ui);
                        }
                        row_index += 1;
                        host_transfer_row(ui, transfer, me);
                    }
                }

                // Prominent Variant C two-pane browser launcher button.
                widgets::rule(ui);
                egui::Frame::new()
                    .inner_margin(Margin::symmetric(16, 10))
                    .show(ui, |ui| {
                        let btn_label = if target.is_empty() {
                            "Open two-pane browser".to_owned()
                        } else {
                            format!("Open two-pane browser with {target}")
                        };
                        let full_w = ui.available_width().max(120.0);
                        let (rect, response) =
                            ui.allocate_exact_size(vec2(full_w, 34.0), Sense::click());
                        let enabled = available && !target.is_empty();
                        let hot = enabled && (response.hovered() || response.has_focus());
                        let (fill, border, ink) = if !enabled {
                            (theme::RAISED, theme::LINE, theme::FAINT)
                        } else if hot {
                            (theme::HOVER, theme::FAINT, theme::TEXT)
                        } else {
                            (theme::RAISED, theme::LINE_STRONG, theme::TEXT)
                        };
                        ui.painter().rect(
                            rect,
                            CornerRadius::same(7),
                            fill,
                            Stroke::new(1.0, border),
                            egui::StrokeKind::Inside,
                        );
                        ui.painter().text(
                            rect.center(),
                            Align2::CENTER_CENTER,
                            &btn_label,
                            theme::regular(12.5),
                            ink,
                        );
                        let response = if enabled {
                            response
                                .on_hover_cursor(CursorIcon::PointingHand)
                                .on_hover_text(
                                    "Browse this computer and the remote computer side by side",
                                )
                        } else {
                            response.on_hover_text("Select an online hosting device first")
                        };
                        if enabled && response.clicked() {
                            *open_two_pane = true;
                        }
                    });
            };

            if height.is_some() {
                egui::ScrollArea::vertical()
                    .id_salt("file_transfers")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        card_body(
                            self,
                            ui,
                            &mut dismiss,
                            &mut open_two_pane,
                            &mut open_local_path,
                            &mut pick_received,
                            &mut reset_received,
                        )
                    });
            } else {
                card_body(
                    self,
                    ui,
                    &mut dismiss,
                    &mut open_two_pane,
                    &mut open_local_path,
                    &mut pick_received,
                    &mut reset_received,
                );
            }

            // Drag-and-drop highlight on the File transfers box.
            if ui.input(|i| !i.raw.hovered_files.is_empty()) {
                let well = ui.min_rect().shrink(6.0);
                let painter = ui.painter();
                painter.rect_filled(
                    well,
                    CornerRadius::same(8),
                    theme::ACCENT_SOFT.gamma_multiply(0.92),
                );
                let outline = [
                    well.left_top(),
                    well.right_top(),
                    well.right_bottom(),
                    well.left_bottom(),
                    well.left_top(),
                ];
                painter.extend(Shape::dashed_line(
                    &outline,
                    Stroke::new(1.0, theme::ACCENT),
                    5.0,
                    4.0,
                ));
                let text = if target.is_empty() {
                    "Release to add the files".to_owned()
                } else {
                    format!("Release to queue files\n{me} → {target} ({dest_short})")
                };
                widgets::text(
                    painter,
                    well.center(),
                    Align2::CENTER_CENTER,
                    &text,
                    theme::regular(13.0),
                    theme::TEXT,
                    (well.width() - 32.0).max(60.0),
                );
            }
        });

        if open_two_pane && !target.is_empty() {
            self.open_two_pane(ui.ctx(), target.clone());
        }
        if let Some(path) = open_local_path
            && let Err(e) = super::open_in_file_manager(&path)
        {
            self.notice = Some(format!("{e:#}"));
        }
        if pick_received {
            self.pick(ui.ctx(), Pick::ReceivedFolder);
        }
        if reset_received {
            self.set_received(None);
        }
        if get_files {
            self.get_files_browser(ui.ctx(), target.clone());
        }
        if open_sync {
            let queued = self.outgoing.iter().find(|p| p.is_dir()).cloned();
            self.sync_dialog = Some(SyncDialog::new(target.clone(), queued));
        }
        if let Some(every) = backup_every {
            self.back_up_queued(&target, every);
        }
        if let Some(i) = dismiss {
            self.sessions.remove(i);
        }
    }

    fn sessions_card(&mut self, ui: &mut Ui, launcher_xid: Option<u32>) {
        let mut dismiss = None;
        widgets::card(ui, None, |ui| {
            let count = self.sessions.iter().filter(|s| !s.is_transfer()).count();
            let desktop = self
                .sessions
                .iter_mut()
                .any(|s| s.is_desktop() && s.proc.running());
            widgets::card_header(
                ui,
                None,
                "Sessions",
                |_| {},
                |ui| {
                    if count > 0 {
                        ui.label(RichText::new(count.to_string()).color(theme::FAINT));
                    }
                    // The session window's shortcuts, while one is open.
                    if desktop {
                        let small = |text: &str| RichText::new(text).small().color(theme::FAINT);
                        ui.spacing_mut().item_spacing.x = 6.0;
                        ui.add_space(8.0);
                        let tip = format!(
                            "{SHORTCUTS}.\nDrop files on a session window to send them to that host."
                        );
                        widgets::icon(ui, Icon::Info, 14.0, theme::FAINT);
                        ui.label(small("Shortcuts")).on_hover_text(tip);
                        for (keys, action) in KEYS {
                            if ui.available_size_before_wrap().x < 130.0 {
                                break;
                            }
                            ui.add_space(4.0);
                            widgets::key(ui, keys);
                            ui.label(small(action));
                        }
                    }
                },
            );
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
                theme::LINE_STRONG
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

/// A rate in bits a second as `850k`, `12.3M` or `1.25G`, for a narrow
/// header. The chip's tooltip has the full figures.
fn short_rate(bytes_per_second: f64) -> String {
    let bits = bytes_per_second * 8.0;
    if bits >= 1e9 {
        format!("{:.2}G", bits / 1e9)
    } else if bits >= 1e6 {
        format!("{:.1}M", bits / 1e6)
    } else {
        format!("{:.0}k", bits / 1e3)
    }
}

/// One kind of network link: lit when this computer is connected through
/// it, with how fast Computer Link is receiving and sending over it. The
/// rates show at every window size, stacked and shortened when narrow.
fn link_chip(
    ui: &mut Ui,
    medium: traffic::Medium,
    meter: &traffic::Meter,
    links: &[traffic::Link],
    width: f32,
) {
    let (icon, name) = match medium {
        traffic::Medium::Ethernet => (Icon::Ethernet, "Ethernet"),
        traffic::Medium::WiFi => (Icon::Wifi, "Wi-Fi"),
    };
    let connected: Vec<_> = links.iter().filter(|l| l.medium == medium).collect();
    let (down, up) = meter.rate(Some(medium));
    let response = egui::Frame::new()
        .stroke(Stroke::new(1.0, theme::LINE_STRONG))
        .corner_radius(14.0)
        .inner_margin(Margin::symmetric(10, 4))
        .show(ui, |ui| {
            ui.spacing_mut().interact_size.y = 18.0;
            ui.spacing_mut().item_spacing.x = 5.0;
            // Laid out from the right, so the last item is added first.
            ui.horizontal(|ui| {
                let color = |rate: f64| {
                    if rate >= 125_000.0 {
                        theme::TEXT
                    } else {
                        theme::MUTED
                    }
                };
                if connected.is_empty() {
                    let text = RichText::new("Off").small().color(theme::FAINT);
                    ui.add(egui::Label::new(text).selectable(false));
                } else if width >= 1000.0 {
                    for (rate, arrow) in [(up, Icon::Up), (down, Icon::Down)] {
                        // Fixed width, so the chip doesn't twitch as the
                        // numbers change.
                        let text = RichText::new(format!("{:<11}", traffic::format_rate(rate)))
                            .font(theme::mono(11.5))
                            .color(color(rate));
                        ui.add(egui::Label::new(text).selectable(false));
                        widgets::icon(ui, arrow, 12.0, theme::FAINT);
                    }
                } else {
                    // Short of room, the rates stack, down over up, in a
                    // box sized for the widest figure so it doesn't twitch.
                    let font = theme::mono(10.5);
                    let text_width = widgets::text_width(ui, "999.9M", font.clone());
                    let size = vec2(10.0 + 3.0 + text_width, 26.0);
                    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
                    let painter = ui.painter();
                    for (row, (rate, arrow)) in
                        [(down, Icon::Down), (up, Icon::Up)].into_iter().enumerate()
                    {
                        let middle = rect.top() + 6.5 + row as f32 * 13.0;
                        let square = Rect::from_center_size(
                            pos2(rect.left() + 5.0, middle),
                            Vec2::splat(10.0),
                        );
                        widgets::paint_icon(painter, square, arrow, theme::FAINT);
                        widgets::text(
                            painter,
                            pos2(rect.left() + 13.0, middle),
                            Align2::LEFT_CENTER,
                            short_rate(rate),
                            font.clone(),
                            color(rate),
                            text_width,
                        );
                    }
                }
                if width >= 1240.0 {
                    let color = if connected.is_empty() {
                        theme::FAINT
                    } else {
                        theme::TEXT
                    };
                    let text = RichText::new(name).font(theme::semibold(12.0)).color(color);
                    ui.add(egui::Label::new(text).selectable(false));
                }
                let color = if connected.is_empty() {
                    theme::LINE_STRONG
                } else {
                    theme::GREEN
                };
                widgets::icon(ui, icon, 16.0, color);
            });
        })
        .response;
    let mut detail = if connected.is_empty() {
        format!("{name}: not connected")
    } else {
        let (received, sent) = meter.total(Some(medium));
        let mut lines: Vec<String> = connected
            .iter()
            .map(|l| format!("{name}: {} ({})", l.ip, l.name))
            .collect();
        lines.push(format!(
            "Computer Link over {name}: receiving {}, sending {}",
            traffic::format_rate(down),
            traffic::format_rate(up),
        ));
        lines.push(format!(
            "Since this window opened: {} received, {} sent",
            traffic::format_bytes(received),
            traffic::format_bytes(sent),
        ));
        lines.join("\n")
    };
    let (received, sent) = meter.total(None);
    if received + sent > 0 {
        detail.push_str(&format!(
            "\nOver neither link (such as a Tailscale exit node): {} received, {} sent",
            traffic::format_bytes(received),
            traffic::format_bytes(sent),
        ));
    }
    response.on_hover_text(detail);
}

/// The host's CPU and GPU meters, in a right-to-left layout. A meter with
/// neither reading is left out.
fn load_meters(ui: &mut Ui, target: &str, load: &HostLoad) {
    let unknown = |what: &str| format!("{target} doesn't report its {what}");
    let gpu = (load.gpu_percent, load.gpu_celsius);
    if gpu != (None, None) {
        let mut hover = format!("GPU utilization and temperature on {target}");
        if gpu.1.is_none() {
            hover = format!("{hover}. {}", unknown("GPU temperature"));
        }
        widgets::meter(ui, "GPU", gpu.0, gpu.1, 83).on_hover_text(hover);
    }
    let cpu = (load.cpu_percent, load.cpu_celsius);
    if cpu != (None, None) {
        let mut hover = format!("CPU usage across all cores and package temperature on {target}");
        if cpu.1.is_none() {
            hover = format!("{hover}. {}", unknown("CPU temperature"));
        }
        widgets::meter(ui, "CPU", cpu.0, cpu.1, 85).on_hover_text(hover);
    }
}

impl Gui {
    /// Watches `device`'s load, or stops when `None`, and returns the latest
    /// reading. A new route or port reconnects.
    fn follow_load(&mut self, ctx: &egui::Context, device: Option<&str>) -> Option<HostLoad> {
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

/// The selected device's name, system, address and hosting state.
fn device_summary(
    ui: &mut Ui,
    target: &str,
    manual: bool,
    device: Option<&Device>,
    state: Option<&AppState>,
    load: Option<HostLoad>,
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
            } else if manual {
                widgets::pill(ui, "Manual address", theme::MUTED, theme::RAISED);
            }
            // Leave the name room on narrow windows.
            if let Some(load) = load.filter(|_| width >= 760.0) {
                ui.add_space(6.0);
                load_meters(ui, target, &load);
            }
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                let symbol = device.map_or(Icon::Monitor, |d| device_icon(&d.node.os));
                widgets::tile(ui, symbol, 46.0, theme::ACCENT_SOFT, theme::ACCENT);
                ui.add_space(6.0);
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 1.0;
                    let title = if target.is_empty() {
                        "Select a device"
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
                            if d.node.online {
                                let (path, color) = path_label(&d.node.path());
                                let color = if color == theme::AMBER {
                                    color
                                } else {
                                    theme::MUTED
                                };
                                let text =
                                    RichText::new(format!("Tailscale path: {path}")).color(color);
                                let label = ui.add(egui::Label::new(text).truncate());
                                if color == theme::AMBER {
                                    label.on_hover_text(
                                        "Traffic goes through a Tailscale relay, which adds delay",
                                    );
                                }
                            }
                            build_label(ui, d);
                        } else if manual {
                            ui.label(muted("Typed address".to_owned()));
                        } else {
                            ui.label(muted(
                                "Pick a computer from the list, or type its address.".to_owned(),
                            ));
                        }
                    });
                });
            });
        },
    );
}

/// One outgoing session. Returns whether a finished one was dismissed.
fn session_row(ui: &mut Ui, session: &mut Session, launcher_xid: Option<u32>) -> bool {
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

    let (action, kind) = match (running, session.is_desktop()) {
        (false, _) => ("Dismiss", Kind::Ghost),
        (true, true) => ("Disconnect", Kind::Danger),
        _ => ("Stop", Kind::Normal),
    };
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
    let stats = stream_stats(&status.stats);
    if running && rect.width() >= 700.0 {
        for &(value, unit) in stats.iter().rev() {
            let unit = widgets::text(
                painter,
                pos2(right, middle + 1.0),
                Align2::RIGHT_CENTER,
                unit,
                theme::regular(11.5),
                theme::MUTED,
                60.0,
            );
            let value = widgets::text(
                painter,
                pos2(unit.left() - 4.0, middle),
                Align2::RIGHT_CENTER,
                value,
                theme::semibold(13.0),
                theme::TEXT,
                60.0,
            );
            right = value.left() - 16.0;
        }
    }

    let state_x = name_x + name_width + 14.0;
    let badge = match status.route.as_str() {
        "" => None,
        "Tailscale" if status.relayed => Some(("Tailscale relay", theme::AMBER, theme::AMBER_SOFT)),
        "LAN" => Some((LOCAL_NETWORK_LABEL, theme::GREEN, theme::GREEN_SOFT)),
        route @ ("Wi-Fi" | "Ethernet") => Some((route, theme::GREEN, theme::GREEN_SOFT)),
        route => Some((route, theme::MUTED, theme::RAISED)),
    };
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

/// One queued file or folder in the File transfers box, with its source path,
/// size, confirmed destination skip status, and remove button.
fn queued_file_row(
    ui: &mut Ui,
    path: &std::path::Path,
    preview: Option<&SendItemPreview>,
    me: &str,
    target: &str,
    dest: &str,
) -> bool {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    let parent = path
        .parent()
        .map(|p| p.display().to_string())
        .filter(|s| !s.is_empty());
    let meta = std::fs::metadata(path).ok();
    let is_dir = meta.as_ref().is_some_and(|m| m.is_dir());

    let (badge, checking, fully_skipped, skip_note) = match preview {
        Some(SendItemPreview::Checking) => {
            (None, true, false, Some("Checking destination…".into()))
        }
        Some(SendItemPreview::Status(SendItemStatus::FileSkipped)) => (
            Some(("Skipped".to_owned(), theme::AMBER, theme::AMBER_SOFT)),
            false,
            true,
            Some(format!(
                "Will be skipped: identical copy already exists on {target}"
            )),
        ),
        Some(SendItemPreview::Status(SendItemStatus::Folder {
            total_files,
            skipped_files,
            to_send_files,
            mkdir_count,
            ..
        })) => {
            if *skipped_files > 0 && *to_send_files == 0 && *mkdir_count == 0 {
                (
                    Some(("Skipped".to_owned(), theme::AMBER, theme::AMBER_SOFT)),
                    false,
                    true,
                    Some(format!(
                        "All {total_files} files already match {target}; nothing to transfer"
                    )),
                )
            } else if *skipped_files > 0 {
                (
                    Some((
                        format!("{skipped_files} of {total_files} skipped"),
                        theme::AMBER,
                        theme::AMBER_SOFT,
                    )),
                    false,
                    false,
                    Some(format!(
                        "{skipped_files} of {total_files} files already match {target}; \
                         {to_send_files} will be sent"
                    )),
                )
            } else {
                (None, false, false, None)
            }
        }
        _ => (None, false, false, None),
    };

    let size_text = match (is_dir, preview, &meta) {
        (
            true,
            Some(SendItemPreview::Status(SendItemStatus::Folder {
                total_files,
                skipped_files,
                to_send_files,
                to_send_bytes,
                mkdir_count,
            })),
            _,
        ) => {
            if *skipped_files > 0 && *to_send_files == 0 && *mkdir_count == 0 {
                "all identical".to_owned()
            } else if *to_send_files > 0 {
                format!(
                    "{to_send_files} to send · {}",
                    crate::transfer::size(*to_send_bytes)
                )
            } else if *total_files == 0 {
                "empty folder".to_owned()
            } else {
                "folder".to_owned()
            }
        }
        (true, _, _) => "folder".to_owned(),
        (false, _, Some(m)) => crate::transfer::size(m.len()),
        (false, _, None) => String::new(),
    };

    let (rect, response) = widgets::row(ui, QUEUED_FILE_ROW, Sense::hover());
    let icon = if is_dir { Icon::Folder } else { Icon::File };
    let icon_color = if fully_skipped {
        theme::AMBER
    } else if is_dir {
        theme::ACCENT
    } else {
        theme::FAINT
    };
    let square =
        Rect::from_center_size(pos2(rect.left() + 24.0, rect.center().y), Vec2::splat(15.0));
    widgets::paint_icon(ui.painter(), square, icon, icon_color);

    let size_color = if fully_skipped {
        theme::FAINT
    } else {
        theme::MUTED
    };
    let size_rect = if !size_text.is_empty() {
        widgets::text(
            ui.painter(),
            pos2(rect.right() - 44.0, rect.center().y),
            Align2::RIGHT_CENTER,
            size_text,
            theme::regular(11.5),
            size_color,
            135.0,
        )
    } else {
        Rect::from_min_size(pos2(rect.right() - 44.0, rect.center().y), Vec2::ZERO)
    };

    let left = rect.left() + 42.0;
    let right_limit = (size_rect.left() - 10.0).max(left + 40.0);
    let top_y = if parent.is_some() {
        rect.top() + 14.0
    } else {
        rect.center().y
    };

    let reserve_badge = if let Some((label, _, _)) = &badge {
        (label.len() as f32 * 6.8 + 20.0).min(140.0)
    } else if checking {
        76.0
    } else {
        0.0
    };
    let name_color = if fully_skipped {
        theme::MUTED
    } else {
        theme::TEXT
    };
    let name_max = (right_limit - left - reserve_badge).max(40.0);
    let name_rect = widgets::text(
        ui.painter(),
        pos2(left, top_y),
        Align2::LEFT_CENTER,
        name.clone(),
        theme::semibold(13.0),
        name_color,
        name_max,
    );
    let badge_x = name_rect.right() + 8.0;
    if let Some((label, color, fill)) = &badge {
        if badge_x + 48.0 <= right_limit {
            widgets::paint_badge(ui.painter(), pos2(badge_x, top_y), label, *color, *fill);
        }
    } else if checking && badge_x + 56.0 <= right_limit {
        widgets::text(
            ui.painter(),
            pos2(badge_x, top_y),
            Align2::LEFT_CENTER,
            "Checking…",
            theme::regular(11.5),
            theme::FAINT,
            right_limit - badge_x,
        );
    }

    if let Some(parent_path) = parent {
        widgets::text(
            ui.painter(),
            pos2(left, rect.bottom() - 11.0),
            Align2::LEFT_CENTER,
            parent_path,
            theme::regular(11.5),
            theme::FAINT,
            right_limit - left,
        );
    }

    let mut hover = if target.is_empty() {
        path.display().to_string()
    } else {
        format!("{}\n{me} → {target} ({dest})", path.display())
    };
    if let Some(note) = skip_note {
        hover.push('\n');
        hover.push_str(&note);
    }
    response.on_hover_text(hover);

    let label = format!("Remove {name}");
    let area = Rect::from_center_size(
        pos2(rect.right() - 24.0, rect.center().y),
        Vec2::splat(24.0),
    );
    widgets::place(
        ui,
        area,
        Button::icon_only(Icon::Close, &label).height(24.0),
    )
    .clicked()
}

fn queued_summary(
    outgoing: &[std::path::PathBuf],
    previews: &std::collections::HashMap<std::path::PathBuf, SendItemPreview>,
    target: &str,
) -> String {
    if outgoing.is_empty() {
        return "Drop files or folders here, or choose with Add…".to_owned();
    }
    let mut files = 0usize;
    let mut folders = 0usize;
    let mut file_bytes = 0u64;
    let mut checking = false;
    let mut skipped_files = 0usize;
    let mut all_confirmed_skipped = true;

    for path in outgoing {
        if let Ok(meta) = std::fs::metadata(path) {
            if meta.is_dir() {
                folders += 1;
            } else {
                files += 1;
                file_bytes = file_bytes.saturating_add(meta.len());
            }
        } else {
            files += 1;
        }
        match previews.get(path) {
            Some(SendItemPreview::Checking) => {
                checking = true;
                all_confirmed_skipped = false;
            }
            Some(SendItemPreview::Status(SendItemStatus::FileSkipped)) => {
                skipped_files += 1;
            }
            Some(SendItemPreview::Status(SendItemStatus::Folder {
                skipped_files: sf,
                to_send_files,
                mkdir_count,
                ..
            })) => {
                skipped_files += *sf;
                if *sf == 0 || *to_send_files > 0 || *mkdir_count > 0 {
                    all_confirmed_skipped = false;
                }
            }
            _ => {
                all_confirmed_skipped = false;
            }
        }
    }

    let mut parts = Vec::new();
    match (files, folders) {
        (f, 0) => parts.push(format!(
            "{f} {} · {}",
            if f == 1 { "file" } else { "files" },
            crate::transfer::size(file_bytes)
        )),
        (0, d) => parts.push(format!("{d} {}", if d == 1 { "folder" } else { "folders" })),
        (f, d) => parts.push(format!(
            "{f} {}, {d} {}",
            if f == 1 { "file" } else { "files" },
            if d == 1 { "folder" } else { "folders" }
        )),
    }
    if checking {
        parts.push("Checking destination…".to_owned());
    } else if all_confirmed_skipped && !target.is_empty() {
        parts.push(format!("all already on {target}"));
    } else if skipped_files > 0 {
        parts.push(format!(
            "{skipped_files} {} will be skipped",
            if skipped_files == 1 { "file" } else { "files" }
        ));
    }
    parts.join(" · ")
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
        theme::semibold(12.5)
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
            theme::regular(11.5),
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
fn transfer_session_row(ui: &mut Ui, session: &mut Session, me: &str) -> bool {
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
        route @ ("Wi-Fi" | "Ethernet") => Some((route, theme::GREEN, theme::GREEN_SOFT)),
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
fn host_transfer_row(ui: &mut Ui, transfer: &crate::transfer::ActiveTransfer, me: &str) {
    let (rect, response) = widgets::row(ui, TRANSFER_ROW, Sense::hover());
    let incoming = transfer.direction == crate::transfer::Direction::Incoming;
    let (from, to) = if incoming {
        (transfer.peer.as_str(), me)
    } else {
        (me, transfer.peer.as_str())
    };
    let pct = transfer
        .done
        .saturating_mul(100)
        .checked_div(transfer.total)
        .map_or(0, |p| p.min(100) as u8);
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

/// Paints a 40×40 circular progress ring with centered percentage text, matching
/// the Variant C receiver banner.
fn paint_progress_ring(ui: &mut Ui, percent: u8) {
    let size = Vec2::splat(40.0);
    let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
    let painter = ui.painter();
    let center = rect.center();
    let radius = 17.5;
    painter.circle_stroke(center, radius, Stroke::new(3.5, theme::LINE));
    let frac = (percent.min(100) as f32) / 100.0;
    if frac > 0.0 {
        let steps = ((frac * 48.0).ceil() as usize).max(2);
        let start = -std::f32::consts::FRAC_PI_2;
        let sweep = frac * std::f32::consts::TAU;
        let points: Vec<egui::Pos2> = (0..=steps)
            .map(|i| {
                let a = start + sweep * (i as f32 / steps as f32);
                pos2(center.x + radius * a.cos(), center.y + radius * a.sin())
            })
            .collect();
        painter.add(Shape::line(points, Stroke::new(3.5, theme::ACCENT)));
    }
    painter.text(
        center,
        Align2::CENTER_CENTER,
        format!("{percent}%"),
        theme::semibold(10.5),
        theme::TEXT,
    );
}

/// Variant C receiver banner shown while another computer is sending files to
/// this computer. Returns the folder path to open when the user clicks "Open folder".
fn incoming_transfer_banner(
    ui: &mut Ui,
    incoming: &[&crate::transfer::ActiveTransfer],
) -> Option<std::path::PathBuf> {
    let first = *incoming.first()?;
    let total_done: u64 = incoming.iter().map(|t| t.done).sum();
    let total_bytes: u64 = incoming.iter().map(|t| t.total).sum();
    let total_bps: u64 = incoming.iter().map(|t| t.bytes_per_sec).sum();
    let pct = total_done
        .saturating_mul(100)
        .checked_div(total_bytes)
        .map_or(0, |p| p.min(100) as u8);
    let eta = incoming.iter().filter_map(|t| t.eta_secs).max();

    let mut open_folder = None;
    let banner_border = Color32::from_rgb(43, 58, 85);
    egui::Frame::new()
        .inner_margin(Margin::symmetric(14, 10))
        .show(ui, |ui| {
            egui::Frame::new()
                .fill(theme::ACCENT_SOFT)
                .stroke(Stroke::new(1.0, banner_border))
                .corner_radius(CornerRadius::same(8))
                .inner_margin(Margin::symmetric(12, 10))
                .show(ui, |ui| {
                    ui.horizontal(|ui| {
                        ui.set_width(ui.available_width());
                        ui.spacing_mut().item_spacing.x = 12.0;
                        paint_progress_ring(ui, pct);

                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            if ui
                                .add(Button::new("Open folder").kind(Kind::Normal).height(28.0))
                                .on_hover_text(&first.folder)
                                .clicked()
                            {
                                open_folder = Some(std::path::PathBuf::from(&first.folder));
                            }

                            ui.with_layout(Layout::top_down(Align::LEFT), |ui| {
                                ui.spacing_mut().item_spacing.y = 3.0;
                                let headline = if incoming.len() == 1 {
                                    format!(
                                        "{} is sending {} into {}",
                                        first.peer, first.file, first.folder
                                    )
                                } else {
                                    format!(
                                        "{} is sending {} items into {}",
                                        first.peer,
                                        incoming.len(),
                                        first.folder
                                    )
                                };
                                ui.add(
                                    egui::Label::new(
                                        RichText::new(headline)
                                            .font(theme::semibold(12.5))
                                            .color(theme::TEXT),
                                    )
                                    .truncate(),
                                );

                                let mut parts = Vec::new();
                                if total_bytes > 0 {
                                    parts.push(format!(
                                        "{} of {}",
                                        crate::transfer::size(total_done),
                                        crate::transfer::size(total_bytes),
                                    ));
                                }
                                if total_bps > 0 {
                                    parts.push(format!("{}/s", crate::transfer::size(total_bps)));
                                }
                                if let Some(secs) = eta {
                                    parts.push(crate::transfer::format_eta(secs));
                                }
                                let sub = if parts.is_empty() {
                                    "Receiving…".to_owned()
                                } else {
                                    parts.join(" · ")
                                };
                                ui.label(RichText::new(sub).small().color(theme::MUTED));
                            });
                        });
                    });
                });
        });
    open_folder
}

/// Variant C "Incoming files" section showing active incoming files and recently
/// verified received files with an Open action.
fn incoming_files_section(
    ui: &mut Ui,
    incoming: &[&crate::transfer::ActiveTransfer],
    recent: &[super::RecentReceived],
) -> Option<std::path::PathBuf> {
    let mut open_path = None;
    let folder_hint = incoming
        .first()
        .map(|t| t.folder.as_str())
        .or_else(|| recent.first().map(|r| r.folder.as_str()))
        .unwrap_or("");

    egui::Frame::new()
        .inner_margin(Margin::symmetric(16, 8))
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 6.0;
            ui.horizontal(|ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    RichText::new("Incoming files")
                        .font(theme::semibold(12.5))
                        .color(theme::TEXT),
                );
                if !folder_hint.is_empty() {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new(folder_hint)
                                    .font(theme::mono(11.5))
                                    .color(theme::MUTED),
                            )
                            .truncate(),
                        )
                        .on_hover_text(folder_hint);
                    });
                }
            });

            for transfer in incoming {
                let pct = transfer
                    .done
                    .saturating_mul(100)
                    .checked_div(transfer.total)
                    .map_or(0, |p| p.min(100) as u8);
                ui.horizontal(|ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.x = 10.0;
                    widgets::tile(ui, Icon::Down, 26.0, theme::ACCENT_SOFT, theme::ACCENT);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        let right = if transfer.bytes_per_sec > 0 {
                            format!(
                                "{pct}% · {}/s",
                                crate::transfer::size(transfer.bytes_per_sec)
                            )
                        } else {
                            format!("{pct}%")
                        };
                        ui.label(RichText::new(right).small().color(theme::MUTED));
                        ui.with_layout(Layout::top_down(Align::LEFT), |ui| {
                            ui.spacing_mut().item_spacing.y = 4.0;
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&transfer.file)
                                        .font(theme::regular(12.5))
                                        .color(theme::TEXT),
                                )
                                .truncate(),
                            );
                            super::files::paint_progress_bar(ui, pct, theme::ACCENT);
                        });
                    });
                });
            }

            for item in recent {
                ui.horizontal(|ui| {
                    ui.set_width(ui.available_width());
                    ui.spacing_mut().item_spacing.x = 10.0;
                    widgets::tile(ui, Icon::Check, 26.0, theme::GREEN_SOFT, theme::GREEN);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 8.0;
                        if ui
                            .add(Button::new("Open").kind(Kind::Ghost).height(24.0))
                            .on_hover_text(&item.folder)
                            .clicked()
                        {
                            let candidate = std::path::PathBuf::from(&item.folder).join(&item.file);
                            open_path = Some(if candidate.exists() {
                                candidate
                            } else {
                                std::path::PathBuf::from(&item.folder)
                            });
                        }
                        let meta = if item.bytes > 0 {
                            format!("{} · verified", crate::transfer::size(item.bytes))
                        } else {
                            "verified".into()
                        };
                        ui.label(RichText::new(meta).small().color(theme::GREEN));
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(&item.file)
                                        .font(theme::regular(12.5))
                                        .color(theme::TEXT),
                                )
                                .truncate(),
                            );
                        });
                    });
                });
            }
        });

    open_path
}

/// Variant C "Allow <device> to write to" section for viewing and changing this
/// computer's received-files folder directly from the File transfers card.
fn receiving_folder_section(
    ui: &mut Ui,
    target: &str,
    configured: Option<&std::path::Path>,
    picking: bool,
    pick_received: &mut bool,
    reset_received: &mut bool,
) {
    let heading = if target.is_empty() {
        "Received files folder".to_owned()
    } else {
        format!("Allow {target} to write to")
    };
    let (display_path, is_default) = match configured {
        Some(dir) => (dir.display().to_string(), false),
        None => (
            crate::transfer::downloads()
                .map(|d| d.display().to_string())
                .unwrap_or_else(|_| "Downloads".into()),
            true,
        ),
    };

    egui::Frame::new()
        .inner_margin(Margin::symmetric(16, 8))
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 5.0;
            ui.horizontal(|ui| {
                ui.set_width(ui.available_width());
                ui.label(
                    RichText::new(&heading)
                        .font(theme::semibold(12.5))
                        .color(theme::TEXT),
                );
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    if ui
                        .add_enabled(
                            !picking,
                            Button::new("Change…").kind(Kind::Ghost).height(24.0),
                        )
                        .on_hover_text("Choose where incoming files are saved on this computer")
                        .clicked()
                    {
                        *pick_received = true;
                    }
                    if !is_default
                        && ui
                            .add(Button::new("Default").kind(Kind::Ghost).height(24.0))
                            .on_hover_text("Use this computer's Downloads folder")
                            .clicked()
                    {
                        *reset_received = true;
                    }
                });
            });

            ui.horizontal(|ui| {
                ui.set_width(ui.available_width());
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    if is_default {
                        widgets::pill(ui, "Default", theme::GREEN, theme::GREEN_SOFT);
                    } else {
                        widgets::pill(ui, "Custom", theme::ACCENT, theme::ACCENT_SOFT);
                    }
                    ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                        ui.add(
                            egui::Label::new(
                                RichText::new(&display_path)
                                    .font(theme::mono(12.0))
                                    .color(theme::TEXT),
                            )
                            .truncate(),
                        )
                        .on_hover_text(&display_path);
                    });
                });
            });

            ui.label(
                RichText::new("Existing files are kept · checked with SHA-256")
                    .small()
                    .color(theme::FAINT),
            );
        });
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
    let label = ui.label(RichText::new(label).color(theme::MUTED));
    egui::ComboBox::from_id_salt(label.id)
        .selected_text(if value.is_empty() {
            "Automatic"
        } else {
            media::codec_name(value).unwrap_or(value.as_str())
        })
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .show_ui(ui, |ui| {
            if ui.selectable_label(value.is_empty(), "Automatic").clicked() {
                value.clear();
                ui.close();
            }
            for &candidate in candidates {
                let name = media::codec_name(candidate).unwrap_or(candidate);
                if ui
                    .selectable_label(value == candidate, name)
                    .on_hover_text(candidate)
                    .clicked()
                {
                    *value = candidate.into();
                    ui.close();
                }
            }
            ui.separator();
            let edit = ui.label("Custom GStreamer element");
            let edit = ui.text_edit_singleline(value).labelled_by(edit.id);
            if edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                ui.close();
            }
        })
        .response
        .labelled_by(label.id);
}

/// Starts a new line unless `width` still fits on this one, so a label stays
/// beside its control.
fn keep_together(ui: &mut Ui, width: f32) {
    if ui.available_size_before_wrap().x < width {
        ui.end_row();
    } else {
        ui.separator();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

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
    fn variant_c_receiver_banner_and_receiving_folder_render_progress_and_speed() {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let transfer = crate::transfer::ActiveTransfer {
            id: 7,
            direction: crate::transfer::Direction::Incoming,
            peer: "desk".into(),
            file: "scene-02.mov".into(),
            folder: r"D:\Received\renders".into(),
            done: 620 * 1024 * 1024,
            total: 1000 * 1024 * 1024,
            bytes_per_sec: 94 * 1024 * 1024,
            eta_secs: Some(20),
        };
        let recent = vec![super::super::RecentReceived {
            peer: "desk".into(),
            file: "intro.mp4".into(),
            folder: r"D:\Received\renders".into(),
            bytes: 1200 * 1024 * 1024,
        }];
        let mut pick_received = false;
        let mut reset_received = false;
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(680.0, 420.0))),
                ..Default::default()
            },
            |ui| {
                incoming_transfer_banner(ui, &[&transfer]);
                incoming_files_section(ui, &[&transfer], &recent);
                receiving_folder_section(
                    ui,
                    "desk",
                    Some(std::path::Path::new(r"D:\Received")),
                    false,
                    &mut pick_received,
                    &mut reset_received,
                );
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
        assert!(texts.iter().any(|t| t == "62%"), "texts: {texts:?}");
        assert!(
            texts.iter().any(|t| t.contains("94.0 MB/s")),
            "texts: {texts:?}"
        );
        assert!(
            texts.iter().any(|t| t.contains("about 20 s left")),
            "texts: {texts:?}"
        );
        assert!(texts.iter().any(|t| t == "Open folder"), "texts: {texts:?}");
        assert!(
            texts.iter().any(|t| t.contains("verified")),
            "texts: {texts:?}"
        );
        assert!(
            texts.iter().any(|t| t == "Allow desk to write to"),
            "texts: {texts:?}"
        );
    }
}
