//! The Linked apps dialog: the apps this computer runs for your other
//! devices, the apps on this computer that may type into a focused session,
//! and which devices run which apps (`linked`, `typing`).

use eframe::egui::{self, RichText};

use super::{theme, widgets};
use crate::linked::Registry;

#[derive(Default)]
pub(super) struct LinkedApps {
    open: bool,
    registry: Registry,
    error: Option<String>,
}

/// A switch the user flipped in the dialog.
enum Change {
    App(String, bool),
    Sender(String, bool),
}

impl LinkedApps {
    pub(super) fn open(&mut self) {
        self.open = true;
        self.reload();
    }

    fn reload(&mut self) {
        match Registry::path().and_then(|path| Registry::load_from(&path)) {
            Ok(registry) => {
                self.registry = registry;
                self.error = None;
            }
            Err(e) => self.error = Some(format!("{e:#}")),
        }
    }

    fn apply(&mut self, change: Change) {
        let result = Registry::path().and_then(|path| {
            Registry::update(&path, |r| match &change {
                Change::App(name, on) => {
                    if let Some(app) = r.apps.get_mut(name) {
                        app.enabled = *on;
                    }
                }
                Change::Sender(name, on) => {
                    r.senders.insert(name.clone(), *on);
                }
            })
        });
        self.reload();
        if let Err(e) = result {
            self.error = Some(format!("{e:#}"));
        }
    }

    /// Shows the dialog while it is open. `offered` lists each online device
    /// with the linked apps its host runs for this computer.
    pub(super) fn show(&mut self, ctx: &egui::Context, offered: &[(String, Vec<String>)]) {
        if !self.open {
            return;
        }
        let mut change = None;
        let mut refresh = false;
        let (close, dismissed) = widgets::dialog(ctx, "linked_apps", 460.0, |ui| {
            let close = widgets::dialog_header(ui, "Linked apps", true);
            let muted = |text: &str| RichText::new(text).color(theme::MUTED);

            section(ui, "Runs on this computer for your other devices");
            if self.registry.apps.is_empty() {
                ui.label(muted(
                    "None yet. Add one with: cl linked register --app NAME -- PROGRAM ARGS",
                ));
            }
            for (name, app) in &self.registry.apps {
                let mut on = app.enabled;
                ui.horizontal(|ui| {
                    if ui.add(widgets::switch(&mut on, name)).changed() {
                        change = Some(Change::App(name.clone(), on));
                    }
                    ui.add(egui::Label::new(muted(&app.command.join(" "))).truncate());
                });
            }

            ui.add_space(6.0);
            section(ui, "May type into a focused session");
            if self.registry.senders.is_empty() {
                ui.label(muted(
                    "None yet. An app appears here the first time it types with cl type.",
                ));
            }
            for (name, allowed) in &self.registry.senders {
                let mut on = *allowed;
                if ui.add(widgets::switch(&mut on, name)).changed() {
                    change = Some(Change::Sender(name.clone(), on));
                }
            }

            ui.add_space(6.0);
            section(ui, "Offered by your devices");
            let mut any = false;
            for (device, apps) in offered.iter().filter(|(_, apps)| !apps.is_empty()) {
                any = true;
                ui.horizontal(|ui| {
                    ui.label(RichText::new(device).font(theme::semibold(12.5)));
                    ui.label(muted(&apps.join(", ")));
                });
            }
            if !any {
                ui.label(muted(
                    "No online device runs a linked app for this computer.",
                ));
            }

            if let Some(error) = &self.error {
                ui.label(RichText::new(error).color(theme::AMBER));
            }
            ui.add_space(4.0);
            refresh = ui.button("Refresh").clicked();
            close
        });
        self.open = !close && !dismissed;
        if let Some(change) = change {
            self.apply(change);
        } else if refresh {
            self.reload();
        }
    }
}

fn section(ui: &mut egui::Ui, title: &str) {
    ui.label(RichText::new(title).font(theme::semibold(13.0)));
}
