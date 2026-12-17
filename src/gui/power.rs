//! Power controls for the selected computer: sleep, restart, shut down and
//! Wake-on-LAN, and whether the computer then went offline or came online.

use std::time::{Duration, Instant};

use super::task::{BgTask, PollState};
use anyhow::Result;
use eframe::egui::{self, Margin, RichText, Ui};
use serde::{Deserialize, Serialize};

use super::widgets::{self, Button, Kind};
use super::{Device, Gui, theme};
use crate::{power, proto::Power};

/// How long the dialog watches for a woken computer to come online.
const WAKE_WAIT: Duration = Duration::from_secs(180);
/// How long it watches for a computer to go offline after sleep or shutdown.
const OFF_WAIT: Duration = Duration::from_secs(90);
/// How often it refreshes the device list while watching.
const WATCH_REFRESH: Duration = Duration::from_secs(4);

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct WakeSettings {
    mac: String,
    /// The computer that sends the packet. Empty for this computer.
    relay: String,
    port: u16,
}

/// Waiting for a computer to change state after a power request.
struct Watch {
    action: Power,
    since: Instant,
    refreshed: Instant,
    /// Whether it reached the state, or `None` while still waiting.
    reached: Option<bool>,
}

pub(super) struct Dialog {
    name: String,
    target: String,
    key: String,
    port: u16,
    wake: WakeSettings,
    confirm: Option<Power>,
    /// Send the wake request on the next frame without a click.
    wake_now: bool,
    pending: BgTask<Result<&'static str>>,
    result: Option<Result<&'static str>>,
    watch: Option<Watch>,
}

/// Where power requests for a device go, and the key its wake settings are
/// saved under.
fn address(name: &str, device: Option<&Device>) -> (String, String) {
    let target = device
        .map(|d| d.node.dns())
        .filter(|name| !name.is_empty())
        .unwrap_or(name)
        .to_string();
    let key = device
        .map(|d| d.node.id.as_str())
        .filter(|id| !id.is_empty())
        .unwrap_or(&target)
        .to_string();
    (target, key)
}

/// The action label for buttons and messages.
fn verb(action: Power) -> &'static str {
    match action {
        Power::Sleep => "Sleep",
        Power::Shutdown => "Shut down",
        Power::Restart => "Restart",
        Power::Wake { .. } => "Wake",
    }
}

/// A small heading over a part of the dialog.
fn section(ui: &mut Ui, title: &str) {
    ui.add_space(6.0);
    ui.label(
        RichText::new(title)
            .font(theme::semibold(11.0))
            .color(theme::FAINT),
    );
}

/// Muted help text that wraps.
fn help(ui: &mut Ui, text: impl Into<String>) {
    let text = RichText::new(text.into()).small().color(theme::MUTED);
    ui.add(egui::Label::new(text).wrap());
}

/// A status line with an optional spinner, wrapped to the dialog's width.
fn status(ui: &mut Ui, spinner: bool, text: impl Into<String>, color: egui::Color32) {
    ui.horizontal_top(|ui| {
        if spinner {
            ui.add(widgets::Spinner::default());
        }
        ui.add(egui::Label::new(RichText::new(text.into()).color(color)).wrap());
    });
}

impl Gui {
    /// Whether Wake-on-LAN was set up for this device in the Power dialog.
    pub(super) fn can_wake(&self, name: &str, device: Option<&Device>) -> bool {
        let (_, key) = address(name, device);
        self.wake_settings
            .get(&key)
            .is_some_and(|w| power::parse_mac(&w.mac).is_ok())
    }

    /// Opens the Power dialog and sends the saved wake request straight away,
    /// so the dialog shows its progress and whether the computer came online.
    pub(super) fn wake_device(&mut self, name: String, device: Option<&Device>) {
        self.open_power_dialog(name, device);
        if let Some(dialog) = &mut self.power_dialog {
            dialog.wake_now = true;
        }
    }

    pub(super) fn open_power_dialog(&mut self, name: String, device: Option<&Device>) {
        let (target, key) = address(&name, device);
        let wake = self
            .wake_settings
            .get(&key)
            .cloned()
            .unwrap_or(WakeSettings {
                mac: String::new(),
                relay: String::new(),
                port: self.remote_port,
            });
        self.power_dialog = Some(Dialog {
            name,
            target,
            key,
            port: self.remote_port,
            wake,
            confirm: None,
            wake_now: false,
            pending: BgTask::default(),
            result: None,
            watch: None,
        });
    }

    pub(super) fn power_window(&mut self, ctx: &egui::Context) {
        let Some(mut dialog) = self.power_dialog.take() else {
            return;
        };
        match dialog.pending.poll_state() {
            PollState::Ready(result) => {
                dialog.result = Some(result);
                self.refresh(ctx.clone(), true);
            }
            PollState::Closed => {
                dialog.result = Some(Err(anyhow::anyhow!(
                    "The power request was interrupted. Try again."
                )));
                self.refresh(ctx.clone(), true);
            }
            PollState::Pending => {}
        }

        // What the device list says now. A typed address has no entry, so
        // its state is unknown and nothing is watched.
        let (online, hosting, others) = {
            let t = self.tailnet.lock().unwrap();
            let found = t
                .devices
                .iter()
                .find(|d| d.node.short_name() == dialog.name);
            let online = found.map(|d| d.node.online && d.lan.is_none());
            let hosting = found.map(|d| {
                matches!(
                    d.state(self.remote_port, t.port),
                    super::AppState::Ready | super::AppState::Busy
                )
            });
            let others: Vec<String> = t
                .devices
                .iter()
                .filter(|d| d.node.online && d.node.short_name() != dialog.name)
                .map(|d| d.node.short_name().to_owned())
                .collect();
            (online, hosting, others)
        };
        self.follow_watch(ctx, &mut dialog, online);

        let busy = dialog.pending.is_running();
        let can_send_power = !matches!(
            (online, hosting),
            (Some(false), _) | (Some(true), Some(false))
        );
        let disabled_reason = if busy {
            "Waiting for the current power request to finish".to_owned()
        } else if online == Some(false) {
            format!("{} is offline", dialog.name)
        } else {
            format!(
                "{} isn't hosting right now. Start Computer Link hosting on {} first.",
                dialog.name, dialog.name
            )
        };
        let mut close = false;
        let mut request = None;
        let mut wake = std::mem::take(&mut dialog.wake_now);
        let ((), dismissed) = widgets::dialog(ctx, "device_power", 420.0, |ui| {
            close = widgets::dialog_header(ui, &format!("Power · {}", dialog.name), !busy);

            if let Some(action) = dialog.confirm {
                if ui.input_mut(|i| i.consume_key(egui::Modifiers::NONE, egui::Key::Escape)) {
                    dialog.confirm = None;
                    return;
                }
                ui.add_space(4.0);
                let question = if matches!(action, Power::Sleep) {
                    format!("Put {} to sleep?", dialog.name)
                } else {
                    format!("{} {}?", verb(action), dialog.name)
                };
                ui.label(RichText::new(question).font(theme::semibold(13.0)));
                help(
                    ui,
                    "Desktop sessions and file transfers on it end. Save your work there first.",
                );
                if !can_send_power {
                    help(ui, &disabled_reason);
                }
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    let go = Button::new(verb(action)).kind(Kind::Danger);
                    if ui
                        .add_enabled(can_send_power, go)
                        .on_disabled_hover_text(&disabled_reason)
                        .clicked()
                    {
                        request = Some((Some(dialog.target.clone()), dialog.port, action));
                        dialog.confirm = None;
                    }
                    if ui.add(Button::new("Cancel").kind(Kind::Ghost)).clicked() {
                        dialog.confirm = None;
                    }
                });
                return;
            }

            ui.add_space(6.0);
            ui.add_enabled_ui(!busy && can_send_power, |ui| {
                ui.horizontal_wrapped(|ui| {
                    for action in [Power::Sleep, Power::Restart, Power::Shutdown] {
                        let label = format!("{}…", verb(action));
                        if ui
                            .add(Button::new(&label))
                            .on_disabled_hover_text(&disabled_reason)
                            .clicked()
                        {
                            dialog.confirm = Some(action);
                            dialog.result = None;
                            dialog.watch = None;
                        }
                    }
                });
            });
            if can_send_power {
                help(
                    ui,
                    "Needs Computer Link hosting or its phone power service running there.",
                );
            } else if online == Some(false) {
                help(ui, format!("{} is offline. Wake it below.", dialog.name));
            } else {
                help(
                    ui,
                    format!(
                        "{} isn't hosting right now. Start Computer Link hosting on {} to use \
                         Sleep, Restart, or Shut down.",
                        dialog.name, dialog.name
                    ),
                );
            }

            section(ui, "WAKE-ON-LAN");
            ui.add_enabled_ui(!busy, |ui| {
                let mac_label =
                    ui.label(RichText::new("MAC address of its wired adapter").color(theme::MUTED));
                let edit = ui
                    .add(
                        egui::TextEdit::singleline(&mut dialog.wake.mac)
                            .hint_text(
                                RichText::new("e.g. 00:11:22:33:44:55").color(theme::PLACEHOLDER),
                            )
                            .font(theme::mono(12.5))
                            .margin(Margin::symmetric(8, 6))
                            .desired_width(f32::INFINITY),
                    )
                    .labelled_by(mac_label.id);
                let mac = power::parse_mac(&dialog.wake.mac);
                if let Err(e) = &mac
                    && !dialog.wake.mac.trim().is_empty()
                    && !edit.has_focus()
                {
                    ui.label(RichText::new(e.to_string()).small().color(theme::RED));
                }
                let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));

                let relay_label = ui.label(RichText::new("Send from").color(theme::MUTED));
                ui.horizontal(|ui| {
                    let relay = dialog.wake.relay.trim().to_owned();
                    let shown = if relay.is_empty() {
                        "This computer".to_owned()
                    } else {
                        relay.clone()
                    };
                    let combo_width = if relay.is_empty() {
                        ui.available_width().max(150.0)
                    } else {
                        (ui.available_width() - 110.0).max(150.0)
                    };
                    egui::ComboBox::from_id_salt("wake_relay")
                        .selected_text(shown)
                        .width(combo_width)
                        .show_ui(ui, |ui| {
                            if ui
                                .selectable_label(relay.is_empty(), "This computer")
                                .clicked()
                            {
                                dialog.wake.relay.clear();
                            }
                            let mut names = others.clone();
                            if !relay.is_empty() && !names.contains(&relay) {
                                names.insert(0, relay.clone());
                            }
                            for name in names {
                                let label = if others.contains(&name) {
                                    name.clone()
                                } else {
                                    format!("{name} (offline)")
                                };
                                if ui.selectable_label(relay == name, label).clicked() {
                                    dialog.wake.relay = name;
                                }
                            }
                        })
                        .response
                        .labelled_by(relay_label.id);
                    if !dialog.wake.relay.trim().is_empty() {
                        let port_label = ui.label(RichText::new("Port").color(theme::MUTED));
                        ui.add(egui::DragValue::new(&mut dialog.wake.port).range(1..=u16::MAX))
                            .labelled_by(port_label.id);
                    }
                });
                help(
                    ui,
                    if dialog.wake.relay.trim().is_empty() {
                        format!(
                            "The packet only reaches this computer's own network. From \
                             elsewhere, send it from a computer on {}'s network that runs \
                             Computer Link.",
                            dialog.name
                        )
                    } else {
                        "That computer broadcasts the packet on its own network.".to_owned()
                    },
                );
                ui.add_space(2.0);
                let send = Button::new("Wake").kind(Kind::Primary);
                let clicked = ui
                    .horizontal_wrapped(|ui| {
                        let clicked = ui
                            .add_enabled(mac.is_ok(), send)
                            .on_disabled_hover_text("Enter a valid MAC address first")
                            .clicked();
                        if mac.is_err() && dialog.wake.mac.trim().is_empty() {
                            ui.label(
                                RichText::new("Enter a valid MAC address to enable Wake")
                                    .small()
                                    .color(theme::MUTED),
                            );
                        }
                        clicked
                    })
                    .inner;
                if (clicked || enter || std::mem::take(&mut wake))
                    && let Ok(mac) = mac
                {
                    let relay = dialog.wake.relay.trim();
                    let relay = (!relay.is_empty()).then(|| relay.to_owned());
                    self.wake_settings
                        .insert(dialog.key.clone(), dialog.wake.clone());
                    request = Some((relay, dialog.wake.port, Power::Wake { mac }));
                }
            });

            // What happened.
            let has_status = busy || dialog.result.is_some() || dialog.watch.is_some();
            if has_status {
                ui.add_space(4.0);
                widgets::rule(ui);
                ui.add_space(4.0);
                Self::power_status(ui, &dialog);
            }
        });

        if let Some((target, port, action)) = request {
            dialog.result = None;
            dialog.pending = BgTask::spawn(self.rt.handle(), ctx, async move {
                power::request(target.as_deref(), port, action).await
            });
            // A quick reboot can happen between device list refreshes.
            dialog.watch = online
                .filter(|_| !matches!(action, Power::Restart))
                .map(|_| Watch {
                    action,
                    since: Instant::now(),
                    refreshed: Instant::now(),
                    reached: None,
                });
        } else if !busy && (close || dismissed) {
            return;
        }
        self.power_dialog = Some(dialog);
    }

    /// Refreshes the device list while a power request's outcome is awaited,
    /// and notes when the computer went offline or came online.
    fn follow_watch(&mut self, ctx: &egui::Context, dialog: &mut Dialog, online: Option<bool>) {
        let Some(watch) = &mut dialog.watch else {
            return;
        };
        if watch.reached.is_some() {
            return;
        }
        let waking = matches!(watch.action, Power::Wake { .. });
        let wait = if waking { WAKE_WAIT } else { OFF_WAIT };
        // A wake packet that wasn't sent can't wake anything, so stop
        // watching. A failed sleep or shutdown may still have taken effect.
        if waking && matches!(dialog.result, Some(Err(_))) {
            watch.reached = Some(false);
            return;
        }
        // Ignore the list from before the request was answered.
        if !dialog.pending.is_running() && online == Some(waking) {
            watch.reached = Some(true);
            return;
        }
        if watch.since.elapsed() >= wait {
            watch.reached = Some(false);
            return;
        }
        if !dialog.pending.is_running() && watch.refreshed.elapsed() >= WATCH_REFRESH {
            watch.refreshed = Instant::now();
            self.refresh(ctx.clone(), true);
        }
        ctx.request_repaint_after(Duration::from_secs(1));
    }

    fn power_status(ui: &mut Ui, dialog: &Dialog) {
        let name = &dialog.name;
        if dialog.pending.is_running() {
            let text = match dialog.watch.as_ref().map(|w| w.action) {
                Some(Power::Wake { .. }) => "Sending the wake packet…".to_owned(),
                Some(action) => format!("Asking {name} to {}…", verb(action).to_lowercase()),
                None => "Sending the power request…".to_owned(),
            };
            status(ui, true, text, theme::MUTED);
            return;
        }
        let Some(watch) = &dialog.watch else {
            // Nothing to watch: say what the request returned.
            match &dialog.result {
                Some(Ok(message)) => status(ui, false, *message, theme::GREEN),
                Some(Err(e)) => status(ui, false, format!("{e:#}"), theme::RED),
                None => {}
            }
            return;
        };
        let waking = matches!(watch.action, Power::Wake { .. });
        let failed = dialog.result.as_ref().and_then(|r| r.as_ref().err());
        match (watch.reached, failed) {
            (Some(true), _) => {
                // A host that went to sleep may not have replied, so its
                // error doesn't matter once it is offline.
                let text = match watch.action {
                    Power::Wake { .. } => format!("{name} is online."),
                    Power::Sleep => format!("{name} is asleep."),
                    Power::Shutdown => format!("{name} has shut down."),
                    Power::Restart => power::accepted_message(watch.action).to_owned(),
                };
                status(ui, false, text, theme::GREEN);
            }
            (_, Some(e)) if waking => status(ui, false, format!("{e:#}"), theme::RED),
            (None, Some(e)) => {
                status(ui, false, format!("{e:#}"), theme::AMBER);
                status(
                    ui,
                    true,
                    format!("Checking whether {name} went offline anyway…"),
                    theme::MUTED,
                );
            }
            (None, None) => {
                let seconds = watch.since.elapsed().as_secs();
                let text = if waking {
                    format!("Wake packet sent. Waiting for {name} to come online… {seconds} s")
                } else {
                    format!("Request accepted. Waiting for {name} to go offline… {seconds} s")
                };
                status(ui, true, text, theme::MUTED);
            }
            (Some(false), failed) => {
                if let Some(e) = failed {
                    status(ui, false, format!("{e:#}"), theme::RED);
                }
                let text = if waking {
                    format!(
                        "{name} hasn't come online after {} minutes. Check that Wake-on-LAN is \
                         on in its firmware and network adapter settings, that the MAC address \
                         is its wired adapter's, and that the packet is sent from its network.",
                        WAKE_WAIT.as_secs() / 60
                    )
                } else {
                    format!(
                        "{name} still shows as online. Check that Computer Link is running there and try again."
                    )
                };
                status(ui, false, text, theme::AMBER);
            }
        }
    }
}
