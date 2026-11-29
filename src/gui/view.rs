//! The launcher window: device sidebar, the selected device's connection, video
//! and file controls, outgoing sessions and the activity bar.

use eframe::egui::{
    self, Align, Align2, Color32, CornerRadius, CursorIcon, Layout, Margin, Rect, RichText, Role,
    Sense, Shape, Stroke, Ui, Vec2, WidgetInfo, pos2, vec2,
};

use super::widgets::{self, Button, Icon, Kind};
use super::{AppState, Device, Gui, Session, theme};
use crate::hosting;
use crate::lan::Route;
use crate::proto::{LibraryReply, LibraryRequest, MediaPath};
use crate::tailnet::{self, Node};

const RAIL_WIDTH: f32 = 292.0;
/// Narrower than this, the sidebar folds into the main column.
const SIDEBAR_FROM: f32 = 820.0;
/// Narrower than this, the video and file cards stack.
const COLUMNS_FROM: f32 = 700.0;
const GAP: f32 = 14.0;
const SESSION_ROW: f32 = 52.0;

/// A snapshot of what Tailscale last reported, taken once per frame.
struct Network {
    me: Option<Node>,
    error: Option<String>,
    devices: Vec<Device>,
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
    pub(super) fn show(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        let net = {
            let t = self.tailnet.lock().unwrap();
            Network {
                me: t.me.clone(),
                error: t.error.clone(),
                devices: t.devices.clone(),
                refreshing: t.refreshing,
                probe_port: t.port,
            }
        };

        self.header(ui, &net);
        self.activity_bar(ui);
        self.take_dropped_files(&ctx);

        // Start on a device that can be connected to, once one is known.
        if self.browser.device.is_empty() {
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
                egui::ScrollArea::vertical()
                    .id_salt("workspace")
                    .auto_shrink(false)
                    .show(ui, |ui| self.workspace(ui, &net, wide));
            });

        if self.host_settings {
            let mut open = true;
            egui::Window::new("Host settings")
                .pivot(Align2::CENTER_CENTER)
                .default_pos(ctx.content_rect().center())
                .default_width(420.0)
                .open(&mut open)
                .collapsible(false)
                .vscroll(true)
                .show(&ctx, |ui| self.host_options(ui));
            self.host_settings = open;
        }
        if self.pairing {
            self.pairing_window(&ctx, net.me.as_ref());
        }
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
                let roomy = ui.available_width() >= 760.0;
                ui.horizontal_centered(|ui| {
                    widgets::tile(ui, Icon::Monitor, 26.0, theme::ACCENT, theme::ACCENT_INK);
                    ui.label(RichText::new("Open Remote Desktop").font(theme::semibold(14.0)));
                    if roomy {
                        ui.label(RichText::new(env!("CARGO_PKG_VERSION")).color(theme::FAINT));
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let refresh = Button::new("Refresh").icon(Icon::Refresh).kind(Kind::Ghost);
                        if ui.add_enabled(!net.refreshing, refresh).clicked() {
                            self.refresh(ui.ctx().clone(), true);
                        }
                        if net.refreshing {
                            ui.add(egui::Spinner::new().size(14.0));
                        }
                        tailscale_chip(ui, net, roomy);
                    });
                });
            });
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
                                let text = RichText::new(&notice).color(theme::RED);
                                ui.add(egui::Label::new(text).truncate())
                                    .on_hover_text(notice);
                            } else if let Some(last) = self.log.lock().unwrap().back() {
                                let text = RichText::new(last)
                                    .font(theme::mono(11.5))
                                    .color(theme::FAINT);
                                ui.add(egui::Label::new(text).truncate());
                            }
                        });
                    },
                );
            });
    }

    fn take_dropped_files(&mut self, ctx: &egui::Context) {
        for file in ctx.input(|i| i.raw.dropped_files.clone()) {
            let path = file.path().to_path_buf();
            if path.is_dir() {
                self.notice = Some(format!(
                    "{} is a folder; only files can be sent",
                    path.display()
                ));
            } else if !self.outgoing.contains(&path) {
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
                    .show(ui, |ui| self.search_field(ui));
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

    fn search_field(&mut self, ui: &mut Ui) {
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
                            .hint_text("Filter devices")
                            .frame(egui::Frame::NONE)
                            .margin(Margin::ZERO)
                            .min_size(vec2(0.0, 20.0))
                            .align(egui::Align2::LEFT_CENTER)
                            .desired_width(width),
                    );
                    widgets::key(ui, "Ctrl K");
                    if ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::K)) {
                        search.request_focus();
                    }
                });
            });
    }

    fn device_list(&mut self, ui: &mut Ui, net: &Network) {
        ui.spacing_mut().item_spacing.y = 2.0;
        let query = self.filter.trim().to_lowercase();
        let mut any = false;
        for (title, group) in [
            ("READY", AppState::Ready),
            ("IN A SESSION", AppState::Busy),
            ("CHECKING", AppState::Checking),
            ("NOT HOSTING", AppState::NotHosting),
            ("REFUSED", AppState::Refused(String::new())),
            ("OFFLINE", AppState::Offline),
        ] {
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
            if rows.is_empty() {
                continue;
            }
            any = true;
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
                "No other computers signed in to your tailnet yet. Phones and tablets pair from \
                 This computer."
            };
            note(ui, text);
        }
    }

    fn device_row(&mut self, ui: &mut Ui, device: &Device, probe_port: Option<u16>) {
        let node = &device.node;
        let name = node.short_name();
        let state = device.state(self.remote_port, probe_port);
        let selected = !self.manual_target && self.browser.device == name;
        let mine = self
            .sessions
            .iter_mut()
            .any(|s| s.mode == "Work / Game" && s.device == name && s.proc.running());
        let (label, color, _) = state_style(state);

        let (rect, response) = widgets::row(ui, 42.0, Sense::click());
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
        let width = rect.right() - 44.0 - x;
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
        if node.online {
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
            widgets::text(
                painter,
                detail_pos,
                Align2::LEFT_CENTER,
                os,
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

        let response = response.on_hover_cursor(CursorIcon::PointingHand);
        if response.clicked() && !selected {
            self.select_device(name, false);
        }
        let address = node.ipv4().map(|ip| ip.to_string()).unwrap_or_default();
        let hover = match state {
            AppState::Refused(why) => format!("{address}\n{why}"),
            _ => format!("{address}\n{label}"),
        };
        response.on_hover_text(hover);
    }

    /// Selects a computer by name or IP, for one that is not in the list.
    fn manual_address(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            let select = Button::new("Select");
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
                .on_hover_text("Connect, browse videos or send files to this address")
                .clicked();
            if (clicked || enter) && !target.is_empty() {
                self.select_device(&target, true);
            }
        });
    }

    fn host_card(&mut self, ui: &mut Ui) {
        #[cfg(target_os = "linux")]
        let hosting = self.host.active();
        #[cfg(target_os = "linux")]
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
            // Only Linux has a background host whose state the launcher can read.
            if cfg!(target_os = "linux") {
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
                let text =
                    RichText::new("Run ord host to host in the foreground.").color(theme::MUTED);
                ui.add(egui::Label::new(text).wrap());
            }
            #[cfg(target_os = "linux")]
            {
                let mut enabled = self.settings.autostart && self.registration == "Enabled";
                ui.horizontal(|ui| {
                    let toggle = widgets::switch(&mut enabled, "Host at sign-in");
                    if ui.add_enabled(!changing, toggle).changed() {
                        self.host_action(ui.ctx(), hosting::set_autostart(enabled));
                    }
                });
                if !matches!(self.registration.as_str(), "" | "Off" | "Enabled") {
                    let text = RichText::new(&self.registration)
                        .small()
                        .color(theme::MUTED);
                    ui.add(egui::Label::new(text).wrap());
                }
            }
            ui.add_space(2.0);
            ui.horizontal_wrapped(|ui| {
                #[cfg(target_os = "linux")]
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
                if ui
                    .add(Button::new("Pair phone").icon(Icon::Phone))
                    .on_hover_text(
                        "Show a QR code that opens ORD in Chrome on your phone or tablet",
                    )
                    .clicked()
                {
                    self.pairing = true;
                    self.phone_read = None;
                }
            });
        });
    }

    fn workspace(&mut self, ui: &mut Ui, net: &Network, wide: bool) {
        if !wide {
            egui::CollapsingHeader::new("Devices and this computer").show(ui, |ui| {
                self.search_field(ui);
                self.device_list(ui, net);
                self.manual_address(ui);
                self.host_card(ui);
            });
            ui.add_space(GAP - ui.spacing().item_spacing.y);
        }

        // The library belongs to one port; start again when it changes.
        if self.browser.port != self.remote_port && !self.browser.target.is_empty() {
            let target = self.browser.device.clone();
            self.select_device(&target, self.manual_target);
        }
        let target = self.browser.device.clone();
        let manual = self.manual_target && !target.is_empty();
        let device = net
            .devices
            .iter()
            .find(|d| !manual && d.node.short_name() == target);
        let state = device.map(|d| d.state(self.remote_port, net.probe_port));
        let can_connect = manual || matches!(state, Some(AppState::Ready));
        let can_share = manual
            || (net.probe_port == Some(self.remote_port)
                && matches!(state, Some(AppState::Ready | AppState::Busy)));

        self.connection_card(ui, device, state, can_connect);
        if can_share && self.browser.target.is_empty() {
            self.browser
                .open(&self.rt, self.remote_port, LibraryRequest::Roots);
        }
        ui.add_space(GAP - ui.spacing().item_spacing.y);

        // The middle cards take whatever the sessions list leaves.
        let rows = self.sessions.len();
        let sessions = 43.0
            + if rows == 0 {
                44.0
            } else {
                rows.min(4) as f32 * (SESSION_ROW + 1.0)
            };
        let height = (ui.available_height() - sessions - GAP).max(210.0);
        let width = ui.available_width();
        if width >= COLUMNS_FROM {
            let left = ((width - GAP) * 0.575).floor();
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = GAP;
                let top_down = Layout::top_down(Align::Min);
                ui.allocate_ui_with_layout(vec2(left, height), top_down, |ui| {
                    ui.set_width(left);
                    self.video_card(ui, can_share, height);
                });
                let right = width - GAP - left;
                ui.allocate_ui_with_layout(vec2(right, height), top_down, |ui| {
                    ui.set_width(right);
                    self.files_card(ui, can_share, height);
                });
            });
        } else {
            self.video_card(ui, can_share, 300.0);
            ui.add_space(GAP - ui.spacing().item_spacing.y);
            self.files_card(ui, can_share, 300.0);
        }
        ui.add_space(GAP - ui.spacing().item_spacing.y);
        self.sessions_card(ui);
    }

    fn connection_card(
        &mut self,
        ui: &mut Ui,
        device: Option<&Device>,
        state: Option<&AppState>,
        ready: bool,
    ) {
        let target = self.browser.device.clone();
        let manual = self.manual_target && !target.is_empty();
        widgets::surface()
            .inner_margin(Margin::symmetric(18, 14))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                device_summary(ui, &target, manual, device, state);
                ui.add_space(4.0);
                widgets::rule(ui);
                ui.add_space(4.0);
                ui.horizontal_wrapped(|ui| {
                    ui.set_row_height(38.0);
                    ui.spacing_mut().item_spacing = vec2(10.0, 8.0);
                    let connect = Button::new("Connect")
                        .icon(Icon::Arrow)
                        .kind(Kind::Primary)
                        .height(38.0);
                    let why = match state {
                        Some(AppState::Busy) => "Another session is using this desktop",
                        Some(AppState::Checking) => "Checking whether this device is hosting",
                        Some(AppState::Offline) => "This device is offline",
                        Some(AppState::Refused(why)) => why.as_str(),
                        Some(_) => "Start hosting on that device and check the remote port",
                        None => "Select a device",
                    };
                    if ui
                        .add_enabled(ready, connect)
                        .on_disabled_hover_text(why)
                        .clicked()
                    {
                        self.connect(ui.ctx(), target.clone(), target.clone());
                    }
                    ui.add(widgets::switch(&mut self.view_only, "View only"))
                        .on_hover_text("Watch without sending keyboard or mouse input");
                    keep_together(ui, 340.0);
                    ui.label(RichText::new("Connect over").color(theme::MUTED));
                    widgets::segmented(
                        ui,
                        &mut self.route,
                        &[
                            (
                                Route::Auto,
                                "Auto",
                                "Stream over your LAN when both devices are on it, otherwise \
                                 over Tailscale",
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
                    keep_together(ui, 350.0);
                    port_setting(ui, "Remote port", &mut self.remote_port);
                    let decoders = self.capabilities.as_ref().map_or(&[][..], |c| &c.decoders);
                    codec_setting(ui, "Decoder", &mut self.decoder, decoders);
                });
                ui.add_space(2.0);
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    widgets::icon(ui, Icon::Info, 14.0, theme::FAINT);
                    let route = match self.route {
                        Route::Auto => {
                            "Auto uses your LAN when both computers share a subnet, otherwise \
                             Tailscale."
                        }
                        Route::Lan => "The connection requires a shared LAN.",
                        Route::Tailscale => "The session uses Tailscale.",
                    };
                    let small = |text: &str| RichText::new(text).small().color(theme::FAINT);
                    ui.label(small(route));
                    for (keys, action) in [
                        ("Ctrl+Alt+G", "mouse"),
                        ("Ctrl+Alt+F", "fullscreen"),
                        ("Ctrl+Alt+Q", "disconnect"),
                    ] {
                        if ui.available_size_before_wrap().x < 150.0 {
                            ui.end_row();
                        } else {
                            ui.add_space(6.0);
                        }
                        widgets::key(ui, keys);
                        ui.label(small(action));
                    }
                });
            });
    }

    fn poll_library(&mut self, ui: &mut Ui) {
        let Some(pending) = &mut self.browser.pending else {
            return;
        };
        match pending.try_recv() {
            Ok(result) => {
                self.browser.pending = None;
                match result {
                    Ok(LibraryReply::Roots(roots)) => self.browser.roots = roots,
                    Ok(LibraryReply::Entries { entries, more }) => {
                        self.browser.entries.extend(entries);
                        self.browser.more = more;
                    }
                    Ok(_) => {
                        self.browser.error = Some("Unexpected reply from the media host.".into())
                    }
                    Err(e) => self.browser.error = Some(format!("{e:#}")),
                }
            }
            Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_millis(100));
            }
            Err(e) => {
                self.browser.pending = None;
                self.browser.error = Some(e.to_string());
            }
        }
    }

    fn video_card(&mut self, ui: &mut Ui, available: bool, height: f32) {
        if available {
            self.poll_library(ui);
        }
        let mut open = None;
        let mut play = None;
        widgets::card(ui, Some(height), |ui| {
            let browser = &self.browser;
            let crumbs: Vec<&str> = match &browser.path {
                _ if !available => Vec::new(),
                None => vec![browser.device.as_str()],
                Some(path) => {
                    let root = browser
                        .roots
                        .iter()
                        .find(|r| r.id == path.library)
                        .map_or("Library", |root| root.name.as_str());
                    [browser.device.as_str(), root]
                        .into_iter()
                        .chain(path.parts.iter().map(String::as_str))
                        .collect()
                }
            };
            widgets::card_header(
                ui,
                Some(Icon::Film),
                "Videos",
                |ui| {
                    if !available {
                        return;
                    }
                    let reload = Button::icon_only(Icon::Refresh, "Reload libraries");
                    if ui.add(reload).clicked() {
                        open = Some(LibraryRequest::Roots);
                    }
                    if let Some(path) = &browser.path {
                        let back = Button::new("Back").icon(Icon::Back).kind(Kind::Ghost);
                        if ui.add(back).clicked() {
                            let mut parent = path.clone();
                            open = Some(if parent.parts.pop().is_some() {
                                LibraryRequest::Browse {
                                    path: parent,
                                    after: None,
                                }
                            } else {
                                LibraryRequest::Roots
                            });
                        }
                    }
                },
                |ui| {
                    if crumbs.is_empty() {
                        return;
                    }
                    ui.add_space(6.0);
                    let text = crumbs.join("  ›  ");
                    let label = RichText::new(&text).small().color(theme::MUTED);
                    ui.add(egui::Label::new(label).truncate())
                        .on_hover_text(text);
                },
            );
            if !available {
                note(ui, "Select a hosting device to browse its video library.");
                return;
            }
            if let Some(error) = &browser.error {
                egui::Frame::new()
                    .inner_margin(Margin::symmetric(14, 10))
                    .show(ui, |ui| {
                        let text = RichText::new(error).color(theme::RED);
                        ui.add(egui::Label::new(text).wrap());
                    });
            }
            egui::ScrollArea::vertical()
                .id_salt("titles")
                .auto_shrink(false)
                .show(ui, |ui| {
                    let Some(path) = &browser.path else {
                        for root in &browser.roots {
                            if library_row(ui, &root.name, true).0 {
                                open = Some(LibraryRequest::Browse {
                                    path: MediaPath {
                                        library: root.id,
                                        parts: Vec::new(),
                                    },
                                    after: None,
                                });
                            }
                        }
                        if browser.pending.is_some() {
                            loading(ui);
                        } else if !browser.target.is_empty()
                            && browser.error.is_none()
                            && browser.roots.is_empty()
                        {
                            note(ui, "This device has no shared video folders.");
                        }
                        return;
                    };
                    for entry in &browser.entries {
                        let (opened, played) = library_row(ui, &entry.name, entry.directory);
                        let mut child = path.clone();
                        child.parts.push(entry.name.clone());
                        if opened {
                            open = Some(LibraryRequest::Browse {
                                path: child,
                                after: None,
                            });
                        } else if played {
                            play = Some((browser.target.clone(), browser.port, child));
                        }
                    }
                    if browser.pending.is_some() {
                        loading(ui);
                    } else if browser.more {
                        ui.vertical_centered(|ui| {
                            ui.add_space(4.0);
                            if ui.add(Button::new("Show more").kind(Kind::Ghost)).clicked() {
                                open = Some(LibraryRequest::Browse {
                                    path: path.clone(),
                                    after: browser.entries.last().map(|e| e.name.clone()),
                                });
                            }
                        });
                    } else if browser.entries.is_empty() && browser.error.is_none() {
                        note(ui, "No videos in this folder.");
                    }
                });
        });
        if let Some(request) = open {
            self.browser.open(&self.rt, self.remote_port, request);
        }
        if let Some((target, port, path)) = play {
            self.play(target, port, path, ui.ctx());
        }
    }

    /// Files dropped on the launcher, waiting to be sent to the selected device.
    fn files_card(&mut self, ui: &mut Ui, available: bool, height: f32) {
        let target = self.browser.device.clone();
        let hovering = ui.input(|i| !i.raw.hovered_files.is_empty());
        widgets::card(ui, Some(height), |ui| {
            widgets::card_header(
                ui,
                Some(Icon::Upload),
                "Send files",
                |ui| {
                    if !target.is_empty() {
                        let text = RichText::new(format!("to {target}"))
                            .small()
                            .color(theme::MUTED);
                        ui.add(egui::Label::new(text).truncate());
                    }
                },
                |_| {},
            );
            ui.add_space(10.0);
            drop_zone(ui, hovering);
            ui.add_space(6.0);

            const FOOTER: f32 = 52.0;
            let list = (ui.available_height() - FOOTER).max(32.0);
            let mut remove = None;
            egui::ScrollArea::vertical()
                .id_salt("outgoing")
                .max_height(list)
                .min_scrolled_height(list)
                .auto_shrink(false)
                .show(ui, |ui| {
                    for (i, path) in self.outgoing.iter().enumerate() {
                        if file_row(ui, path) {
                            remove = Some(i);
                        }
                    }
                });
            if let Some(i) = remove {
                self.outgoing.remove(i);
            }
            widgets::rule(ui);
            egui::Frame::new()
                .inner_margin(Margin::symmetric(14, 8))
                .show(ui, |ui| {
                    let width = ui.available_width();
                    ui.allocate_ui_with_layout(
                        vec2(width, 34.0),
                        Layout::right_to_left(Align::Center),
                        |ui| {
                            ui.spacing_mut().item_spacing.x = 6.0;
                            let count = self.outgoing.len();
                            let label = match count {
                                0 => "Send files".to_owned(),
                                1 => "Send 1 file".to_owned(),
                                n => format!("Send {n} files"),
                            };
                            let send = Button::new(&label).kind(Kind::Outline);
                            if ui.add_enabled(available && count > 0, send).clicked() {
                                self.send_files(ui.ctx(), target.clone(), target.clone());
                            }
                            let clear = Button::new("Clear").kind(Kind::Ghost);
                            if ui.add_enabled(count > 0, clear).clicked() {
                                self.outgoing.clear();
                            }
                            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                let text = RichText::new(
                                    "Saved in its Downloads folder. Existing files are kept.",
                                )
                                .small()
                                .color(theme::FAINT);
                                ui.add(egui::Label::new(text).wrap());
                            });
                        },
                    );
                });
        });
    }

    fn sessions_card(&mut self, ui: &mut Ui) {
        let mut dismiss = None;
        widgets::card(ui, None, |ui| {
            let count = self.sessions.len();
            let desktop = self.sessions.iter().any(|s| s.mode == "Work / Game");
            widgets::card_header(
                ui,
                None,
                "Sessions",
                |ui| {
                    if desktop && ui.available_width() > 460.0 {
                        let hint = "Drop files on a session window to send them to that host";
                        ui.label(RichText::new(hint).small().color(theme::FAINT));
                    }
                },
                |ui| {
                    if count > 0 {
                        ui.label(RichText::new(count.to_string()).color(theme::FAINT));
                    }
                },
            );
            if count == 0 {
                note(ui, "No outgoing sessions.");
            }
            for (i, session) in self.sessions.iter_mut().enumerate() {
                if i > 0 {
                    widgets::rule(ui);
                }
                if session_row(ui, session) {
                    dismiss = Some(i);
                }
            }
        });
        if let Some(i) = dismiss {
            self.sessions.remove(i);
        }
    }
}

fn tailscale_chip(ui: &mut Ui, net: &Network, roomy: bool) {
    egui::Frame::new()
        .stroke(Stroke::new(1.0, theme::LINE_STRONG))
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
                        ui.add(egui::Label::new(text).truncate())
                            .on_hover_text(error);
                    });
                    widgets::dot(ui, theme::RED);
                }
                (Some(me), None) => {
                    if roomy && let Some(ip) = me.ipv4() {
                        ui.label(
                            RichText::new(ip.to_string())
                                .monospace()
                                .color(theme::MUTED),
                        );
                    }
                    ui.label(RichText::new(me.short_name()).font(theme::semibold(12.0)));
                    ui.label(RichText::new("Tailscale").small().color(theme::MUTED));
                    widgets::dot(ui, theme::GREEN);
                }
                (None, None) => {
                    let text = RichText::new("Checking Tailscale…")
                        .small()
                        .color(theme::MUTED);
                    ui.label(text);
                    widgets::dot(ui, theme::AMBER);
                }
            });
        });
}

/// The selected device's name, system, address and hosting state.
fn device_summary(
    ui: &mut Ui,
    target: &str,
    manual: bool,
    device: Option<&Device>,
    state: Option<&AppState>,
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

fn loading(ui: &mut Ui) {
    ui.vertical_centered(|ui| {
        ui.add_space(8.0);
        ui.add(egui::Spinner::new().size(18.0));
    });
}

/// A folder or video. Returns whether it was opened or played.
fn library_row(ui: &mut Ui, name: &str, directory: bool) -> (bool, bool) {
    let sense = if directory {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = widgets::row(ui, 34.0, sense);
    let hot = ui.rect_contains_pointer(rect) || response.has_focus();
    if hot {
        ui.painter().rect_filled(rect, 0.0, theme::RAISED);
    }
    ui.painter()
        .hline(rect.x_range(), rect.bottom(), Stroke::new(1.0, theme::LINE));
    let square =
        Rect::from_center_size(pos2(rect.left() + 22.0, rect.center().y), Vec2::splat(15.0));
    let (symbol, color) = if directory {
        (Icon::Folder, theme::AMBER)
    } else {
        (Icon::Film, theme::FAINT)
    };
    widgets::paint_icon(ui.painter(), square, symbol, color);
    let x = rect.left() + 40.0;
    widgets::text(
        ui.painter(),
        pos2(x, rect.center().y),
        Align2::LEFT_CENTER,
        name,
        theme::regular(13.0),
        theme::TEXT,
        rect.right() - x - 90.0,
    );
    if directory {
        response.widget_info(|| WidgetInfo::labeled(Role::Button, true, name));
        let clicked = response.on_hover_cursor(CursorIcon::PointingHand).clicked();
        return (clicked, false);
    }
    let label = format!("Play {name}");
    let kind = if hot { Kind::Primary } else { Kind::Ghost };
    let play = Button::new("Play").icon(Icon::Play).kind(kind).height(24.0);
    let size = vec2(play.width(ui), 24.0);
    let area = Rect::from_min_size(
        pos2(rect.right() - 12.0 - size.x, rect.center().y - size.y / 2.0),
        size,
    );
    let button = widgets::place(ui, area, play);
    button.widget_info(|| WidgetInfo::labeled(Role::Button, true, &label));
    (false, button.clicked())
}

fn drop_zone(ui: &mut Ui, hovering: bool) {
    let (row, _) = widgets::row(ui, 58.0, Sense::hover());
    let rect = row.shrink2(vec2(14.0, 0.0));
    let color = if hovering {
        theme::ACCENT
    } else {
        theme::LINE_STRONG
    };
    if hovering {
        ui.painter()
            .rect_filled(rect, CornerRadius::same(8), theme::ACCENT_SOFT);
    }
    let outline = [
        rect.left_top(),
        rect.right_top(),
        rect.right_bottom(),
        rect.left_bottom(),
        rect.left_top(),
    ];
    ui.painter().extend(Shape::dashed_line(
        &outline,
        Stroke::new(1.0, color),
        5.0,
        4.0,
    ));
    let text = if hovering {
        "Release to add the files"
    } else {
        "Drop files anywhere on this window"
    };
    let ink = if hovering { theme::TEXT } else { theme::MUTED };
    let label = widgets::text(
        ui.painter(),
        rect.center() + vec2(12.0, 0.0),
        Align2::CENTER_CENTER,
        text,
        theme::regular(13.0),
        ink,
        rect.width() - 48.0,
    );
    let square = Rect::from_center_size(
        pos2(label.left() - 14.0, rect.center().y),
        Vec2::splat(16.0),
    );
    widgets::paint_icon(ui.painter(), square, Icon::Upload, ink);
}

/// A queued file. Returns whether it should be removed.
fn file_row(ui: &mut Ui, path: &std::path::Path) -> bool {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    let size = std::fs::metadata(path)
        .map(|m| crate::transfer::size(m.len()))
        .unwrap_or_default();
    let (rect, response) = widgets::row(ui, 32.0, Sense::hover());
    let square =
        Rect::from_center_size(pos2(rect.left() + 22.0, rect.center().y), Vec2::splat(15.0));
    widgets::paint_icon(ui.painter(), square, Icon::File, theme::FAINT);
    let size = widgets::text(
        ui.painter(),
        pos2(rect.right() - 44.0, rect.center().y),
        Align2::RIGHT_CENTER,
        size,
        theme::regular(11.5),
        theme::FAINT,
        90.0,
    );
    let x = rect.left() + 40.0;
    widgets::text(
        ui.painter(),
        pos2(x, rect.center().y),
        Align2::LEFT_CENTER,
        name.clone(),
        theme::regular(13.0),
        theme::TEXT,
        size.left() - x - 10.0,
    );
    response.on_hover_text(path.display().to_string());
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

/// One outgoing session. Returns whether a finished one was dismissed.
fn session_row(ui: &mut Ui, session: &mut Session) -> bool {
    let running = session.proc.running();
    let status = session.proc.status();
    let state = match (&session.proc.exited, running) {
        (Some(why), false) => why.clone(),
        _ => status.text.clone(),
    };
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

    let (action, kind) = match (running, session.mode) {
        (false, _) => ("Dismiss", Kind::Ghost),
        (true, "Work / Game") => ("Disconnect", Kind::Danger),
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

    // Stream numbers, from the right.
    let mut right = button_rect.left() - 20.0;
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
        "LAN" => Some(("LAN", theme::GREEN, theme::GREEN_SOFT)),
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
    if widgets::place(ui, button_rect, button).clicked() {
        if running {
            session.proc.stop();
        } else {
            return true;
        }
    }
    false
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
            value.as_str()
        })
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .show_ui(ui, |ui| {
            if ui.selectable_label(value.is_empty(), "Automatic").clicked() {
                value.clear();
                ui.close();
            }
            for &candidate in candidates {
                if ui.selectable_label(value == candidate, candidate).clicked() {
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
