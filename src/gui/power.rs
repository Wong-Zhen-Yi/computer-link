//! Power controls for the selected computer.

use anyhow::Result;
use eframe::egui;
use serde::{Deserialize, Serialize};
use tokio::sync::oneshot;

use super::{AppState, Device, Gui, theme};
use crate::{power, proto::Power};

#[derive(Clone, Deserialize, Serialize)]
pub(super) struct WakeSettings {
    mac: String,
    relay: String,
    port: u16,
}

pub(super) struct Dialog {
    name: String,
    target: String,
    key: String,
    port: u16,
    can_power_off: bool,
    wake: WakeSettings,
    confirm: Option<Power>,
    pending: Option<oneshot::Receiver<Result<&'static str>>>,
    result: Option<Result<&'static str>>,
}

impl Gui {
    pub(super) fn open_power_dialog(
        &mut self,
        name: String,
        device: Option<&Device>,
        state: Option<&AppState>,
    ) {
        let target = device
            .map(|d| d.node.dns())
            .filter(|name| !name.is_empty())
            .unwrap_or(&name)
            .to_string();
        let key = device
            .map(|d| d.node.id.as_str())
            .filter(|id| !id.is_empty())
            .unwrap_or(&target)
            .to_string();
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
            can_power_off: self.manual_target
                || matches!(state, Some(AppState::Ready | AppState::Busy)),
            name,
            target,
            key,
            port: self.remote_port,
            wake,
            confirm: None,
            pending: None,
            result: None,
        });
    }

    pub(super) fn power_window(&mut self, ctx: &egui::Context) {
        let Some(mut dialog) = self.power_dialog.take() else {
            return;
        };
        if let Some(pending) = &mut dialog.pending {
            match pending.try_recv() {
                Ok(result) => dialog.result = Some(result),
                Err(oneshot::error::TryRecvError::Closed) => {
                    dialog.result = Some(Err(anyhow::anyhow!("The power request was interrupted")));
                }
                Err(oneshot::error::TryRecvError::Empty) => {}
            }
            if dialog.result.is_some() {
                dialog.pending = None;
                self.refresh(ctx.clone(), true);
            }
        }

        let busy = dialog.pending.is_some();
        let mut close = false;
        let mut request = None;
        let modal = egui::Modal::new(egui::Id::unique("device_power")).show(ctx, |ui| {
            ui.set_width(360.0);
            ui.heading(format!("Power · {}", dialog.name));
            ui.add_space(6.0);
            if let Some(action) = dialog.confirm {
                let (question, label) = match action {
                    Power::Sleep => ("Put this computer to sleep?", "Sleep"),
                    Power::Shutdown => ("Shut down this computer?", "Shut down"),
                    Power::Wake { .. } => unreachable!(),
                };
                ui.label(question);
                ui.label("This will interrupt active sessions and file transfers. Save your work first.");
                ui.horizontal(|ui| {
                    if ui.button("Back").clicked() {
                        dialog.confirm = None;
                    }
                    if ui.button(label).clicked() {
                        request = Some((Some(dialog.target.clone()), dialog.port, action));
                        dialog.confirm = None;
                    }
                });
                return;
            }
            ui.add_enabled_ui(!busy, |ui| {
                ui.horizontal(|ui| {
                    for (label, action) in [("Sleep…", Power::Sleep), ("Shut down…", Power::Shutdown)] {
                        if ui.add_enabled(dialog.can_power_off, egui::Button::new(label))
                            .on_disabled_hover_text("This computer needs to be online and hosting")
                            .clicked()
                        {
                            dialog.confirm = Some(action);
                            dialog.result = None;
                        }
                    }
                });
                ui.separator();
                ui.label("Wake-on-LAN");
                ui.label("Enter the wired adapter’s MAC address. Set a relay if you’re on a different LAN.");
                egui::Grid::new("wake_settings").show(ui, |ui| {
                    ui.label("MAC address");
                    ui.text_edit_singleline(&mut dialog.wake.mac);
                    ui.end_row();
                    ui.label("Relay");
                    ui.add(egui::TextEdit::singleline(&mut dialog.wake.relay).hint_text("This computer"));
                    ui.end_row();
                    if !dialog.wake.relay.trim().is_empty() {
                        ui.label("Relay port");
                        ui.add(egui::DragValue::new(&mut dialog.wake.port).range(1..=u16::MAX));
                        ui.end_row();
                    }
                });
                if ui.button("Wake").clicked() {
                    match power::parse_mac(&dialog.wake.mac) {
                        Ok(mac) => {
                            let relay = dialog.wake.relay.trim();
                            let relay = (!relay.is_empty()).then(|| relay.to_owned());
                            self.wake_settings.insert(dialog.key.clone(), dialog.wake.clone());
                            request = Some((relay, dialog.wake.port, Power::Wake { mac }));
                        }
                        Err(e) => dialog.result = Some(Err(e)),
                    }
                }
            });
            if busy {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label("Sending power request…");
                });
            } else if let Some(result) = &dialog.result {
                match result {
                    Ok(message) => ui.label(*message),
                    Err(e) => ui.colored_label(theme::RED, format!("{e:#}")),
                };
            }
            close = ui.add_enabled(!busy, egui::Button::new("Close")).clicked();
        });

        if let Some((target, port, action)) = request {
            let (send, recv) = oneshot::channel();
            let ctx = ctx.clone();
            dialog.result = None;
            dialog.pending = Some(recv);
            self.rt.spawn(async move {
                let _ = send.send(power::request(target.as_deref(), port, action).await);
                ctx.request_repaint();
            });
        } else if !busy && (close || modal.should_close()) {
            return;
        }
        self.power_dialog = Some(dialog);
    }
}
