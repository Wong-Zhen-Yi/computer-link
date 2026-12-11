//! The launcher's shell and its Computers page: the header, every hosting
//! computer's screen at once, the computers that can't be shown, and the dock
//! of open sessions and transfers.

use std::net::SocketAddr;

use eframe::egui::{
    self, Align, Align2, CornerRadius, CursorIcon, Key, Layout, Margin, Rect, RichText, Role,
    Sense, Stroke, StrokeKind, Ui, Vec2, WidgetInfo, pos2, vec2,
};

use super::view::{self, DesktopPrimary, Network};
use super::widgets::{self, Button, Icon, Kind};
use super::{AppState, Device, Gui, LOCAL_NETWORK_LABEL, backups, settings_page, theme};
use crate::hosting;

/// Central width from which the side panel sits beside the screens. Narrower,
/// it takes their place.
const INSPECTOR_FROM: f32 = 760.0;
pub(super) const INSPECTOR_WIDTH: f32 = 352.0;
const TILE_MIN: f32 = 290.0;
const TILE_MAX: f32 = 560.0;
const TILE_GAP: f32 = 18.0;
const CAPTION: f32 = 42.0;
/// The strip of buttons along the bottom of a screen.
const STRIP: f32 = 48.0;
const LINE: f32 = 46.0;
/// A dock entry's width, enough for a session's buttons beside its name.
const CHIP: f32 = 400.0;

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum Page {
    #[default]
    Computers,
    Transfers,
    Settings,
}

/// One computer's tool, filling the Computers page.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Sheet {
    Files,
    Terminal,
    Displays,
}

/// What this launcher can do with one computer's desktop.
pub(super) struct Desktop {
    /// This launcher's running session there.
    pub(super) live: Option<usize>,
    pub(super) busy: bool,
    pub(super) primary: DesktopPrimary,
}

impl Desktop {
    /// The primary button's label, screen-reader name, tooltip and icon.
    pub(super) fn button(
        &self,
        target: &str,
    ) -> (&'static str, String, &'static str, Option<Icon>) {
        match self.primary {
            DesktopPrimary::Show => (
                "Show window",
                format!("Show {target}'s session window"),
                "Ask the system to show this session window",
                None,
            ),
            DesktopPrimary::TakeOver => (
                "Take over",
                format!("Take over desktop session on {target}"),
                "Another computer is in a session on this desktop. Take over ends that session",
                Some(Icon::Arrow),
            ),
            DesktopPrimary::Connect => (
                "Connect",
                format!("Connect to {target}"),
                view::SHORTCUTS,
                Some(Icon::Arrow),
            ),
        }
    }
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

        self.poll_folder_sync(&ctx);
        self.poll_remote_hosting(&ctx);
        self.poll_end_session(&ctx);
        self.poll_activity(&ctx);
        self.header(ui, &net);
        self.notice_bar(ui);
        let terminal = self.sheet() == Some(Sheet::Terminal);
        self.terminal.poll_hidden(ui, terminal);
        self.take_dropped_files(&ctx);

        // Start on another computer that can be connected to, once one is known.
        if self.selection.device.is_empty() {
            let checking = net.devices.iter().any(|d| d.app == AppState::Checking);
            let first = net
                .devices
                .iter()
                .find(|d| {
                    d.app == AppState::Ready && !self.is_local_topology_target(d.node.short_name())
                })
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
        self.dock(ui, me, &host_transfers, launcher_xid);

        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(theme::BG))
            .show(ui, |ui| match (self.page, self.sheet()) {
                (Page::Computers, None) => self.computers(ui, &net, launcher_xid),
                (Page::Computers, Some(sheet)) => {
                    padded(ui, |ui| self.sheet_page(ui, sheet, &net, me));
                }
                (Page::Transfers, _) => padded(ui, |ui| {
                    let reachable = self.selected_can_share(&net);
                    let height = ui.available_height();
                    self.transfers_card(ui, me, reachable, &host_transfers, Some(height));
                }),
                (Page::Settings, _) => padded(ui, |ui| self.settings_page(ui, &net)),
            });

        self.setup_window(&ctx);
        if self.tailscale.show(self.rt.handle(), &ctx) {
            self.refresh(ctx.clone(), true);
        }
        #[cfg(any(target_os = "linux", windows))]
        self.internet_sharing.show(&ctx);
        self.power_window(&ctx);
        self.phone_window(&ctx, net.me.as_ref());
        if self.folder_sync.popup_open {
            self.show_sync_dialog(&ctx, me);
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
                let width = ui.available_width();
                ui.horizontal_centered(|ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    if width >= 620.0 {
                        widgets::tile(ui, Icon::Monitor, 26.0, theme::ACCENT, theme::ACCENT_INK);
                        ui.add_space(4.0);
                    }
                    let transfers = self.sessions.iter().filter(|s| s.is_transfer()).count()
                        + self.host_transfers.len();
                    let transfers = if transfers == 0 {
                        "Transfers".to_owned()
                    } else {
                        format!("Transfers {transfers}")
                    };
                    for (page, label) in [
                        (Page::Computers, "Computers"),
                        (Page::Transfers, transfers.as_str()),
                        (Page::Settings, "Settings"),
                    ] {
                        let kind = if self.page == page {
                            Kind::Normal
                        } else {
                            Kind::Ghost
                        };
                        if ui.add(Button::new(label).kind(kind).height(30.0)).clicked() {
                            // Computers also leads back from one computer's tool.
                            if page == Page::Computers && self.page == page {
                                self.close_sheet(ui.ctx());
                            }
                            self.page = page;
                        }
                    }
                    ui.add_space(4.0);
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
                        let refresh = Button::icon_only(Icon::Refresh, "Refresh");
                        if ui
                            .add_enabled(!net.refreshing, refresh)
                            .on_hover_text("Look for devices again")
                            .on_disabled_hover_text("Looking for devices…")
                            .clicked()
                        {
                            self.refresh(ui.ctx().clone(), true);
                        }
                        if view::tailscale_chip(ui, net, width) {
                            self.tailscale.open(self.rt.handle(), ui.ctx());
                        }
                        if width >= 900.0 {
                            let (label, color, hover) = match &self.host {
                                hosting::State::Ready(at) => ("Hosting", theme::GREEN, at.as_str()),
                                hosting::State::Busy(who) => {
                                    ("In a session", theme::GREEN, who.as_str())
                                }
                                hosting::State::Starting => ("Starting…", theme::AMBER, ""),
                                hosting::State::Waiting(why) => {
                                    ("Waiting", theme::AMBER, why.as_str())
                                }
                                hosting::State::Blocked(why) => {
                                    ("Hosting blocked", theme::RED, why.as_str())
                                }
                                hosting::State::Stopped => ("Not hosting", theme::FAINT, ""),
                            };
                            let hover = format!("This computer's hosting. {hover}");
                            let button = Button::new(label)
                                .name("This computer's hosting")
                                .kind(Kind::Ghost);
                            if ui.add(button).on_hover_text(hover.trim_end()).clicked() {
                                self.page = Page::Settings;
                                self.section = settings_page::Section::ThisComputer;
                            }
                            widgets::dot(ui, color);
                        }
                    });
                });
            });
    }

    /// The last thing that went wrong, until it is dismissed.
    fn notice_bar(&mut self, ui: &mut Ui) {
        let Some(notice) = self.notice.clone() else {
            return;
        };
        egui::Panel::top("notice")
            .frame(
                egui::Frame::new()
                    .fill(theme::RED_SOFT)
                    .inner_margin(Margin::symmetric(16, 5)),
            )
            .show(ui, |ui| {
                let width = ui.available_width();
                ui.allocate_ui_with_layout(
                    vec2(width, 26.0),
                    Layout::right_to_left(Align::Center),
                    |ui| {
                        let dismiss = Button::icon_only(Icon::Close, "Dismiss").height(24.0);
                        if ui.add(dismiss).clicked() {
                            self.notice = None;
                        }
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            let text = RichText::new(view::headline(&notice)).color(theme::RED);
                            ui.add(egui::Label::new(text).truncate())
                                .on_hover_text(&notice);
                        });
                    },
                );
            });
    }

    /// Open sessions, and on the wall the transfers too.
    fn dock(
        &mut self,
        ui: &mut Ui,
        me: &str,
        host_transfers: &[crate::transfer::ActiveTransfer],
        launcher_xid: Option<u32>,
    ) {
        // The Transfers page and the file browser list them already.
        let transfers = self.page != Page::Transfers && self.sheet() != Some(Sheet::Files);
        let host_transfers = if transfers { host_transfers } else { &[] };
        if host_transfers.is_empty() && !self.sessions.iter().any(|s| transfers || !s.is_transfer())
        {
            return;
        }
        let mut dismiss = None;
        egui::Panel::bottom("dock")
            .frame(
                egui::Frame::new()
                    .fill(theme::RAIL)
                    .inner_margin(Margin::symmetric(14, 8)),
            )
            .show(ui, |ui| {
                egui::ScrollArea::horizontal()
                    .id_salt("dock")
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.horizontal_top(|ui| {
                            ui.spacing_mut().item_spacing.x = 10.0;
                            for (i, session) in self.sessions.iter_mut().enumerate() {
                                if session.is_transfer() {
                                    if transfers {
                                        chip(ui, |ui| {
                                            if view::transfer_session_row(ui, session, me) {
                                                dismiss = Some(i);
                                            }
                                        });
                                    }
                                } else {
                                    chip(ui, |ui| {
                                        if view::session_row_column(ui, session, launcher_xid) {
                                            dismiss = Some(i);
                                        }
                                    });
                                }
                            }
                            for transfer in host_transfers {
                                chip(ui, |ui| view::host_transfer_row(ui, transfer, me));
                            }
                        });
                    });
            });
        if let Some(i) = dismiss {
            self.sessions.remove(i);
        }
    }

    /// The tool open over the wall, if any.
    pub(super) fn sheet(&self) -> Option<Sheet> {
        if self.page != Page::Computers {
            None
        } else if self.two_pane.is_some() {
            Some(Sheet::Files)
        } else if self.displays_open {
            Some(Sheet::Displays)
        } else if self.terminal.open {
            Some(Sheet::Terminal)
        } else {
            None
        }
    }

    pub(super) fn open_sheet(&mut self, ctx: &egui::Context, sheet: Sheet, target: &str) {
        let manual = self.manual_target && self.selection.device == target;
        self.close_sheet(ctx);
        self.select_device(target, manual);
        self.page = Page::Computers;
        match sheet {
            Sheet::Files => self.open_two_pane(ctx, target.to_owned()),
            Sheet::Displays => self.displays_open = true,
            Sheet::Terminal => self.terminal.toggle(ctx),
        }
    }

    pub(super) fn close_sheet(&mut self, ctx: &egui::Context) {
        self.two_pane = None;
        self.displays_open = false;
        if self.terminal.open {
            self.terminal.toggle(ctx);
        }
    }

    fn sheet_page(&mut self, ui: &mut Ui, sheet: Sheet, net: &Network, me: &str) {
        if sheet == Sheet::Files {
            // It has a title row of its own.
            self.show_two_pane(ui, me);
            return;
        }
        let ctx = ui.ctx().clone();
        let mut switch_to = None;
        let mut back = false;
        ui.horizontal(|ui| {
            let button = Button::new("All computers")
                .icon(Icon::Back)
                .kind(Kind::Ghost);
            back = ui.add(button).clicked();
            let title = match sheet {
                Sheet::Files => "File transfers",
                Sheet::Terminal => "Terminal",
                Sheet::Displays => "Displays",
            };
            ui.label(RichText::new(title).font(theme::semibold(15.0)));
            switch_to = self.sheet_device_menu(ui, sheet);
        });
        ui.add_space(4.0);
        match sheet {
            Sheet::Files => {}
            Sheet::Terminal => {
                let node = net
                    .devices
                    .iter()
                    .find(|d| !self.manual_target && d.node.short_name() == self.selection.device)
                    .map(|d| &d.node);
                self.terminal.show(ui, node);
            }
            Sheet::Displays => self.displays_sheet(ui),
        }
        if let Some(name) = switch_to {
            self.open_sheet(&ctx, sheet, &name);
        } else if back {
            self.close_sheet(&ctx);
        }
    }

    /// Picks the computer an open tool is for. Returns a different choice.
    pub(super) fn sheet_device_menu(&self, ui: &mut Ui, sheet: Sheet) -> Option<String> {
        let names: Vec<String> = {
            let (devices, port) = {
                let t = self.tailnet.lock().unwrap();
                (t.devices.clone(), t.port)
            };
            devices
                .iter()
                .filter(|d| {
                    let local = self.is_local_topology_target(d.node.short_name());
                    match sheet {
                        Sheet::Files => !local && showable(d.state(self.remote_port, port)),
                        Sheet::Terminal => super::terminal::can_open(d),
                        Sheet::Displays => local || showable(d.state(self.remote_port, port)),
                    }
                })
                .map(|d| d.node.short_name().to_owned())
                .collect()
        };
        let current = &self.selection.device;
        let mut chosen = None;
        let response = egui::ComboBox::from_id_salt("sheet_device")
            .width(180.0)
            .truncate()
            .selected_text(current)
            .show_ui(ui, |ui| {
                for name in names {
                    if ui.selectable_label(&name == current, &name).clicked() && &name != current {
                        chosen = Some(name);
                    }
                }
            });
        response.response.on_hover_text("Switch computer");
        chosen
    }

    /// Whether files can be sent to the selected computer.
    pub(super) fn selected_can_share(&self, net: &Network) -> bool {
        let target = &self.selection.device;
        if target.is_empty() || self.is_local_topology_target(target) {
            return false;
        }
        self.manual_target
            || net.devices.iter().any(|d| {
                d.node.short_name() == target && showable(d.state(self.remote_port, net.probe_port))
            })
    }

    /// The Computers page.
    fn computers(&mut self, ui: &mut Ui, net: &Network, launcher_xid: Option<u32>) {
        let wide = ui.available_width() >= INSPECTOR_FROM;
        let open = self.inspector.unwrap_or(wide) && !self.selection.device.is_empty();
        if !open {
            // Nothing shows the readings.
            self.follow_load(ui.ctx(), None);
        }
        if open && !wide {
            self.inspector_panel(ui, net, launcher_xid);
            return;
        }
        if open {
            egui::Panel::right("inspector")
                .exact_size(INSPECTOR_WIDTH)
                .resizable(false)
                .frame(egui::Frame::new().fill(theme::PANEL))
                .show(ui, |ui| self.inspector_panel(ui, net, launcher_xid));
        }
        egui::CentralPanel::default()
            .frame(egui::Frame::new().fill(theme::BG))
            .show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .id_salt("wall")
                    .auto_shrink(false)
                    .show(ui, |ui| padded(ui, |ui| self.wall(ui, net, launcher_xid)));
            });
    }

    /// The computers that match the filter, as those with a screen to show,
    /// the rest, and this one.
    fn sorted<'a>(
        &self,
        net: &'a Network,
    ) -> (Vec<&'a Device>, Vec<&'a Device>, Option<&'a Device>) {
        let mut local = None;
        let (mut screens, mut others) = (Vec::new(), Vec::new());
        for device in self
            .listed(net, &self.filter)
            .into_iter()
            .flat_map(|(_, rows)| rows)
        {
            if self.is_local_topology_target(device.node.short_name()) {
                local = Some(device);
            } else if showable(device.state(self.remote_port, net.probe_port)) {
                screens.push(device);
            } else {
                others.push(device);
            }
        }
        // By name, so a screen stays put when a session starts on it.
        screens.sort_by_key(|d| d.node.short_name().to_ascii_lowercase());
        (screens, others, local)
    }

    fn wall(&mut self, ui: &mut Ui, net: &Network, launcher_xid: Option<u32>) {
        let (screens, others, local) = self.sorted(net);
        self.previews
            .retain(|name, _| screens.iter().any(|d| d.node.short_name() == name));

        let width = ui.available_width();
        ui.allocate_ui(vec2(width.min(320.0), 34.0), |ui| {
            self.search_field(ui, net);
        });
        ui.add_space(8.0);

        let columns =
            (((width + TILE_GAP) / (TILE_MIN + TILE_GAP)) as usize).clamp(1, screens.len().max(1));
        self.wall_columns = columns;
        let tile = ((width - TILE_GAP * (columns - 1) as f32) / columns as f32).min(TILE_MAX);
        for row in screens.chunks(columns) {
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = TILE_GAP;
                for device in row {
                    self.tile(ui, device, tile, net, launcher_xid);
                }
            });
            ui.add_space(10.0);
        }
        if screens.is_empty() && others.is_empty() {
            ui.add_space(24.0);
            ui.vertical_centered(|ui| {
                let filtering = !self.filter.trim().is_empty();
                let (title, text) = if filtering {
                    ("No matching devices", "")
                } else {
                    (
                        "No other computers yet",
                        if net.error.is_none() && !net.refreshing {
                            "Install Computer Link on another computer and sign in to the same \
                             Tailscale account. It shows up here by itself."
                        } else {
                            view::no_devices_yet(net)
                        },
                    )
                };
                ui.label(RichText::new(title).font(theme::semibold(20.0)));
                ui.add(egui::Label::new(RichText::new(text).color(theme::MUTED)).wrap());
                if !filtering && net.error.is_some() {
                    ui.add_space(8.0);
                    let button = Button::new("Connect Tailscale")
                        .kind(Kind::Primary)
                        .height(38.0);
                    if ui.add(button).clicked() {
                        self.tailscale.open(self.rt.handle(), ui.ctx());
                    }
                }
            });
            ui.add_space(24.0);
        }
        if !others.is_empty() {
            heading(ui, "Not available now");
            for device in others {
                self.device_line(ui, device, net);
            }
        }
        if let Some(device) = local {
            heading(ui, "This computer");
            self.device_line(ui, device, net);
        }
        heading(ui, "Not listed?");
        ui.add_space(4.0);
        self.manual_address(ui);
    }

    /// One computer's live screen, its name, and what can be done with it.
    fn tile(
        &mut self,
        ui: &mut Ui,
        device: &Device,
        width: f32,
        net: &Network,
        launcher_xid: Option<u32>,
    ) {
        let name = device.node.short_name();
        let state = device.state(self.remote_port, net.probe_port);
        let desktop = self.desktop(name, *state == AppState::Busy);
        let mine = desktop.live.is_some();
        let selected = !self.manual_target && self.selection.device == name;
        let height = (width * 9.0 / 16.0).round();
        let (rect, _) = ui.allocate_exact_size(vec2(width, height + CAPTION), Sense::hover());
        let picture = Rect::from_min_size(rect.min, vec2(width, height));
        let response = ui.interact(
            picture,
            ui.scope_id().with(("screen", name)),
            Sense::click(),
        );
        let (label, color, _) = view::state_style(state);
        response.widget_info(|| {
            WidgetInfo::selected(
                Role::ListBoxOption,
                true,
                selected,
                format!("{name}, {label}"),
            )
        });
        let visible = ui.is_rect_visible(picture);
        let note = self.paint_screen(ui, picture, name, visible);
        let (line, weight) = if response.has_focus() || selected {
            (theme::ACCENT, 2.0)
        } else if response.hovered() {
            (theme::CONTROL_BORDER, 1.0)
        } else {
            (theme::LINE, 1.0)
        };
        ui.painter().rect_stroke(
            picture,
            CornerRadius::same(10),
            Stroke::new(weight, line),
            StrokeKind::Inside,
        );
        if mine {
            let at = picture.left_top() + vec2(10.0, 18.0);
            widgets::paint_badge(
                ui.painter(),
                at,
                "Connected",
                theme::GREEN,
                theme::GREEN_SOFT,
            );
        } else if *state == AppState::Busy {
            let at = picture.left_top() + vec2(10.0, 18.0);
            widgets::paint_badge(
                ui.painter(),
                at,
                "In a session",
                theme::AMBER,
                theme::AMBER_SOFT,
            );
        }

        self.caption(ui, device, state, rect.with_min_y(picture.bottom()), color);

        // On the selected screen always, so they work without a mouse.
        if selected || ui.rect_contains_pointer(picture) {
            self.tile_buttons(ui, picture, device, &desktop, launcher_xid);
        }

        let connect = response.double_clicked()
            || (response.has_focus() && ui.input(|i| i.key_pressed(Key::Enter)));
        if connect {
            let ctx = ui.ctx().clone();
            self.select_device(name, false);
            self.run_primary(&ctx, name, &desktop, launcher_xid);
        } else if response.clicked() {
            self.select_device(name, false);
            self.inspector = Some(true);
        }
        let address = device
            .node
            .ipv4()
            .map(|ip| ip.to_string())
            .unwrap_or_default();
        let mut hover = format!("{name}\n{address}\n{label}. Double-click to connect");
        if device.lan.is_some() {
            hover.push_str(
                "\nTailscale can't reach it, so this uses the pairing saved the last time both \
                 were on Tailscale",
            );
        }
        if let Some((_, _, build)) = view::build_mark(device) {
            hover.push('\n');
            hover.push_str(&build);
        }
        if let Some(note) = note {
            hover.push('\n');
            hover.push_str(&note);
        }
        response
            .on_hover_cursor(CursorIcon::PointingHand)
            .on_hover_text(hover);
    }

    /// The line under a screen: the computer's name and how it is reached.
    fn caption(
        &mut self,
        ui: &mut Ui,
        device: &Device,
        state: &AppState,
        rect: Rect,
        color: egui::Color32,
    ) {
        let name = device.node.short_name();
        let middle = rect.top() + 18.0;
        let mut right = rect.right() - 4.0;
        if let Some(addr) = self.update_addr(device, state) {
            let at = Rect::from_center_size(pos2(right - 13.0, middle), Vec2::splat(26.0));
            right -= 32.0;
            self.remote_update_button(ui, at, addr, name);
        }
        let painter = ui.painter();
        painter.circle_filled(pos2(rect.left() + 8.0, middle), 4.0, color);
        let (path, ink) = match device.lan {
            Some("LAN") => (format!("{LOCAL_NETWORK_LABEL} only"), theme::AMBER),
            Some(route) => (format!("{route} only"), theme::AMBER),
            None => view::path_label(&device.node.path()),
        };
        let path = widgets::text(
            painter,
            pos2(right, middle),
            Align2::RIGHT_CENTER,
            path,
            theme::regular(11.5),
            ink,
            rect.width() * 0.4,
        );
        let x = rect.left() + 20.0;
        let room = path.left() - 10.0 - x;
        let title = widgets::text(
            painter,
            pos2(x, middle),
            Align2::LEFT_CENTER,
            name,
            theme::semibold(13.5),
            theme::TEXT,
            room,
        );
        widgets::text(
            painter,
            pos2(title.right() + 8.0, middle),
            Align2::LEFT_CENTER,
            view::os_name(&device.node.os),
            theme::regular(12.0),
            theme::FAINT,
            (room - title.width() - 8.0).max(0.0),
        );
    }

    fn tile_buttons(
        &mut self,
        ui: &mut Ui,
        picture: Rect,
        device: &Device,
        desktop: &Desktop,
        launcher_xid: Option<u32>,
    ) {
        let name = device.node.short_name();
        let ctx = ui.ctx().clone();
        let strip = Rect::from_min_max(
            pos2(picture.left() + 2.0, picture.bottom() - STRIP),
            picture.max - Vec2::splat(2.0),
        );
        let bottom = CornerRadius {
            nw: 0,
            ne: 0,
            sw: 8,
            se: 8,
        };
        ui.painter()
            .rect_filled(strip, bottom, theme::PANEL.gamma_multiply(0.92));
        let middle = strip.center().y;

        let (label, access, hover, icon) = desktop.button(name);
        let mut button = Button::new(label)
            .name(&access)
            .kind(Kind::Primary)
            .height(30.0);
        if let Some(icon) = icon {
            button = button.icon(icon);
        }
        let size = vec2(button.width(ui), 30.0);
        let at = Rect::from_min_size(pos2(strip.left() + 8.0, middle - 15.0), size);
        if widgets::place(ui, at, button)
            .on_hover_text(hover)
            .clicked()
        {
            self.select_device(name, false);
            self.run_primary(&ctx, name, desktop, launcher_xid);
        }
        if desktop.live.is_some() {
            let access = format!("Disconnect desktop session on {name}");
            let button = Button::new("Disconnect")
                .name(&access)
                .kind(Kind::Danger)
                .height(30.0);
            let size = vec2(button.width(ui), 30.0);
            let at = Rect::from_min_size(pos2(at.right() + 6.0, middle - 15.0), size);
            if widgets::place(ui, at, button).clicked() {
                self.disconnect(&ctx, name, Some(device));
            }
        }
        let mut right = strip.right() - 8.0;
        for (icon, tip, sheet) in [
            (
                Icon::Terminal,
                format!("Terminal on {name}"),
                Sheet::Terminal,
            ),
            (Icon::Folder, format!("Files on {name}"), Sheet::Files),
        ] {
            if sheet == Sheet::Terminal && !super::terminal::can_open(device) {
                continue;
            }
            let at = Rect::from_center_size(pos2(right - 15.0, middle), Vec2::splat(30.0));
            right -= 36.0;
            let button = Button::icon_only(icon, &tip)
                .kind(Kind::Normal)
                .height(30.0);
            if widgets::place(ui, at, button).clicked() {
                self.open_sheet(&ctx, sheet, name);
            }
        }
    }

    /// A computer with no screen to show: offline, not hosting, or this one.
    fn device_line(&mut self, ui: &mut Ui, device: &Device, net: &Network) {
        let ctx = ui.ctx().clone();
        let name = device.node.short_name();
        let state = device.state(self.remote_port, net.probe_port);
        let local = self.is_local_topology_target(name);
        let selected = !self.manual_target && self.selection.device == name;
        let (label, color, _) = view::state_style(state);
        let (rect, response) = widgets::row(ui, LINE, Sense::click());
        response.widget_info(|| {
            WidgetInfo::selected(
                Role::ListBoxOption,
                true,
                selected,
                format!("{name}, {label}"),
            )
        });
        let painter = ui.painter();
        if selected || response.hovered() {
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
                StrokeKind::Inside,
            );
        }
        let middle = rect.center().y;
        let icon = Rect::from_center_size(pos2(rect.left() + 20.0, middle), Vec2::splat(18.0));
        widgets::paint_icon(
            painter,
            icon,
            view::device_icon(&device.node.os),
            theme::FAINT,
        );

        let mut right = rect.right() - 10.0;
        let changing = matches!(&self.remote_host_job, Some((d, _, _)) if d == name);
        let starting = if changing {
            "Starting…"
        } else {
            "Start hosting"
        };
        let action = if local {
            Some("Arrange displays")
        } else if *state == AppState::NotHosting {
            Some(starting)
        } else if *state == AppState::Offline && self.can_wake(name, Some(device)) {
            Some("Wake")
        } else {
            None
        };
        let mut act = false;
        if let Some(action) = action {
            let access = format!("{action} on {name}");
            let button = Button::new(action).name(&access);
            let size = vec2(button.width(ui), 28.0);
            let at = Rect::from_min_size(pos2(right - size.x, middle - 14.0), size);
            right = at.left() - 10.0;
            act = widgets::place(ui, at, button).clicked();
        }
        let painter = ui.painter();
        let x = rect.left() + 40.0;
        let title = widgets::text(
            painter,
            pos2(x, middle),
            Align2::LEFT_CENTER,
            name,
            theme::semibold(13.0),
            theme::TEXT,
            (right - x) * 0.6,
        );
        let detail = match (state, device.node.last_seen()) {
            (AppState::Offline, Some(at)) => {
                format!("Offline, seen {}", backups::ago(at, backups::now()))
            }
            _ if local => view::os_name(&device.node.os).to_owned(),
            (AppState::Refused(why), _) => why.clone(),
            _ => label.to_owned(),
        };
        let ink = match state {
            _ if local => theme::FAINT,
            AppState::Refused(_) => color,
            _ => theme::FAINT,
        };
        let x = title.right() + 12.0;
        widgets::text(
            painter,
            pos2(x, middle),
            Align2::LEFT_CENTER,
            detail,
            theme::regular(12.0),
            ink,
            right - x,
        );
        if act {
            if local {
                self.open_sheet(&ctx, Sheet::Displays, name);
            } else if *state == AppState::NotHosting {
                if self.remote_host_job.is_none() {
                    let addr = self.remote_addr(name, Some(device));
                    self.set_remote_hosting(&ctx, name.to_owned(), addr, true);
                }
            } else {
                self.wake_device(name.to_owned(), Some(device));
            }
        } else if response.clicked() {
            self.select_device(name, false);
            self.inspector = Some(true);
        }
        response.on_hover_cursor(CursorIcon::PointingHand);
    }

    /// Where to ask `device` to update Computer Link, when it can.
    pub(super) fn update_addr(&self, device: &Device, state: &AppState) -> Option<SocketAddr> {
        (device.can_update && device.node.online && device.lan.is_none() && showable(state))
            .then(|| device.node.ipv4())
            .flatten()
            .map(|ip| SocketAddr::new(ip, self.remote_port))
    }

    pub(super) fn remote_update_button(
        &mut self,
        ui: &mut Ui,
        rect: Rect,
        addr: SocketAddr,
        name: &str,
    ) {
        if self.remote_updates.iter().any(|job| job.addr == addr) {
            widgets::place(ui, rect, egui::Spinner::new().size(14.0))
                .on_hover_text(format!("Updating Computer Link on {name}…"));
        } else {
            let label = format!("Update Computer Link on {name}");
            let button = Button::icon_only(Icon::Update, &label).height(26.0);
            if widgets::place(ui, rect, button).clicked() {
                self.start_remote_update(addr, name, ui.ctx());
            }
        }
    }

    pub(super) fn desktop(&mut self, target: &str, busy: bool) -> Desktop {
        let live = self.sessions.iter_mut().enumerate().find_map(|(i, s)| {
            (s.device == target && s.is_desktop() && s.proc.running()).then_some(i)
        });
        let shown = live.is_some_and(|i| !self.sessions[i].proc.status().route.is_empty());
        Desktop {
            live,
            busy,
            primary: view::desktop_primary(live.is_some(), shown, busy),
        }
    }

    pub(super) fn run_primary(
        &mut self,
        ctx: &egui::Context,
        target: &str,
        desktop: &Desktop,
        launcher_xid: Option<u32>,
    ) {
        match (desktop.primary, desktop.live) {
            (DesktopPrimary::Show, Some(i)) => self.sessions[i].proc.show_window(launcher_xid),
            _ => self.connect(ctx, target.to_owned(), target.to_owned()),
        }
    }

    pub(super) fn disconnect(
        &mut self,
        ctx: &egui::Context,
        target: &str,
        device: Option<&Device>,
    ) {
        let addr = self.remote_addr(target, device);
        self.end_session(ctx, target.to_owned(), addr);
    }

    pub(super) fn remote_addr(&self, target: &str, device: Option<&Device>) -> String {
        device
            .map(|d| d.node.dns())
            .filter(|name| !name.is_empty())
            .unwrap_or(target)
            .to_owned()
    }

    /// The arrow keys move the selection through the wall while nothing else
    /// is typed into. Enter in the filter selects the first match, or
    /// connects to the selected device once it is selected and ready.
    pub(super) fn list_keys(&mut self, ui: &mut Ui, net: &Network, filter_enter: bool) {
        let (screens, others, local) = self.sorted(net);
        let shown = screens.len();
        let order: Vec<&Device> = screens.into_iter().chain(others).chain(local).collect();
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
                    // Don't open a session to this machine.
                    if !self.is_local_topology_target(&name) {
                        self.connect(ui.ctx(), name.clone(), name);
                    }
                }
                Some(_) => {}
                None => self.select_device(order[0].node.short_name(), false),
            }
            return;
        }
        let focus = ui.memory(|m| m.focused());
        let filtering = focus == Some(egui::Id::unique(view::FILTER));
        if focus.is_some() && !filtering {
            return;
        }
        // The arrows belong to an open dialog or dropdown, not the wall behind it.
        if ui.memory(|m| m.top_modal_layer().is_some()) || egui::Popup::is_any_open(ui.ctx()) {
            return;
        }
        let key = [
            Key::ArrowDown,
            Key::ArrowUp,
            Key::ArrowRight,
            Key::ArrowLeft,
        ]
        .into_iter()
        .find(|key| ui.input(|i| i.key_pressed(*key)));
        // Left and right move the cursor in the filter.
        let key = key.filter(|key| !filtering || matches!(key, Key::ArrowDown | Key::ArrowUp));
        let Some(key) = key else {
            return;
        };
        let next = match at {
            None => 0,
            Some(i) => step(i, key, shown, order.len(), self.wall_columns.max(1)),
        };
        if Some(next) != at {
            self.select_device(order[next].node.short_name(), false);
        }
    }
}

/// Where an arrow key leads from `at`, in `shown` screens laid out in
/// `columns` followed by a plain list, `len` computers in all.
fn step(at: usize, key: Key, shown: usize, len: usize, columns: usize) -> usize {
    let next = match key {
        Key::ArrowRight => at + 1,
        Key::ArrowLeft => at.saturating_sub(1),
        // Off the last row of screens, into the list under them.
        Key::ArrowDown if at < shown && at + columns < shown => at + columns,
        Key::ArrowDown if at < shown => shown,
        Key::ArrowDown => at + 1,
        Key::ArrowUp if at < shown && at < columns => at,
        Key::ArrowUp if at < shown => at - columns,
        _ => at.saturating_sub(1),
    };
    next.min(len - 1)
}

/// Whether a computer in this state has a screen to show.
pub(super) fn showable(state: &AppState) -> bool {
    matches!(state, AppState::Ready | AppState::Busy)
}

fn padded(ui: &mut Ui, add: impl FnOnce(&mut Ui)) {
    egui::Frame::new()
        .inner_margin(Margin::symmetric(20, 16))
        .show(ui, add);
}

fn heading(ui: &mut Ui, text: &str) {
    ui.add_space(12.0);
    ui.label(RichText::new(text).color(theme::FAINT));
    ui.add_space(2.0);
}

fn chip(ui: &mut Ui, add: impl FnOnce(&mut Ui)) {
    ui.allocate_ui_with_layout(vec2(CHIP, 0.0), Layout::top_down(Align::Min), |ui| {
        ui.set_max_width(CHIP);
        widgets::card(ui, None, add);
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arrows_follow_the_rows_of_screens_then_the_list() {
        // Five screens in rows of three, then two more computers.
        let go = |at, key| step(at, key, 5, 7, 3);
        assert_eq!(go(0, Key::ArrowDown), 3);
        assert_eq!(go(2, Key::ArrowDown), 5);
        assert_eq!(go(3, Key::ArrowUp), 0);
        assert_eq!(go(1, Key::ArrowUp), 1);
        assert_eq!(go(5, Key::ArrowUp), 4);
        assert_eq!(go(6, Key::ArrowDown), 6);
        assert_eq!(go(0, Key::ArrowLeft), 0);
        assert_eq!(go(2, Key::ArrowRight), 3);
        // No screens at all.
        assert_eq!(step(0, Key::ArrowDown, 0, 2, 3), 1);
    }

    #[test]
    fn updating_a_computer_does_not_select_it() {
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
            node: crate::tailnet::Node {
                host_name: "workshop".into(),
                tailscale_ips: vec![addr.ip()],
                online: true,
                ..crate::tailnet::Node::default()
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
                    screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(292.0, 120.0))),
                    events,
                    ..Default::default()
                },
                |ui| {
                    let rect = Rect::from_min_size(ui.cursor().min, Vec2::splat(26.0));
                    button = rect.center();
                    let addr = app.update_addr(&device, &AppState::Ready).unwrap();
                    app.remote_update_button(ui, rect, addr, "workshop");
                },
            );
            output.textures_delta.clear();
        }
        assert_eq!(app.selection.device, "selected");
        assert_eq!(app.remote_updates.len(), 1);
        assert_eq!(app.remote_updates[0].addr, addr);

        app.rt.block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(5), server)
                .await
                .unwrap()
                .unwrap();
        });
        // Wait for the request's task to pass the reply back to the launcher.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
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
}
