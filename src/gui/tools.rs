//! Run maintenance commands away from egui and the streaming runtime.
use eframe::egui::{self, Ui};
use std::{
    process::Command,
    sync::mpsc::{self, Receiver, TryRecvError},
};

#[derive(Default)]
pub(super) struct Tools {
    device: String,
    search: String,
    source: String,
    snapshot: String,
    destination: String,
    remote: String,
    output: String,
    pending: Option<Receiver<String>>,
}

impl Tools {
    fn run(&mut self, ui: &Ui, args: &[&str]) {
        if self.pending.is_some() {
            return;
        }
        let mut cmd = match std::env::current_exe() {
            Ok(path) => Command::new(path),
            Err(e) => {
                self.output = e.to_string();
                return;
            }
        };
        cmd.args(args);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(crate::CREATE_NO_WINDOW);
        }
        let (tx, rx) = mpsc::channel();
        self.pending = Some(rx);
        self.output.clear();
        let ctx = ui.ctx().clone();
        std::thread::spawn(move || {
            let text = match cmd.output() {
                Ok(out) => {
                    let mut text = String::from_utf8_lossy(&out.stdout).into_owned();
                    if !out.status.success() {
                        text.push_str(&format!(
                            "\nFailed ({})\n{}",
                            out.status,
                            String::from_utf8_lossy(&out.stderr)
                        ));
                    }
                    text
                }
                Err(e) => e.to_string(),
            };
            let _ = tx.send(text);
            ctx.request_repaint();
        });
    }

    pub(super) fn show(&mut self, ui: &mut Ui, port: u16) {
        if let Some(rx) = &self.pending {
            match rx.try_recv() {
                Ok(text) => {
                    self.pending = None;
                    self.output = text;
                }
                Err(TryRecvError::Disconnected) => {
                    self.pending = None;
                    self.output = "Check stopped".into();
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        ui.collapsing("Update health, streaming and recovery", |ui| {
            ui.add_enabled_ui(self.pending.is_none(), |ui| self.actions(ui, port));
            if self.pending.is_some() {
                ui.horizontal(|ui| {
                    ui.add(super::widgets::Spinner::default());
                    ui.label("Working…");
                });
            }
            if !self.output.is_empty() {
                egui::ScrollArea::vertical()
                    .max_height(260.)
                    .show(ui, |ui| {
                        ui.add(
                            egui::Label::new(egui::RichText::new(&self.output).monospace())
                                .wrap()
                                .selectable(true),
                        );
                    });
            }
        });
    }
    fn actions(&mut self, ui: &mut Ui, port: u16) {
        let port = port.to_string();
        ui.horizontal_wrapped(|ui| {
            if ui.button("Check updates on all computers").clicked() {
                self.run(ui, &["health", "--port", &port]);
            }
            if ui.button("Local 1080p60 benchmark").clicked() {
                self.run(ui, &["benchmark"]);
            }
        });
        field(
            ui,
            "Tailscale computer (optional for diagnostics)",
            &mut self.device,
        );
        let device = self.device.trim().to_owned();
        ui.horizontal_wrapped(|ui| {
            if ui.button("Diagnose stream").clicked() {
                let mut args = vec!["diagnose", "--port", &port];
                if !device.is_empty() {
                    args.extend(["--", &device]);
                }
                self.run(ui, &args);
            }
            if ui
                .add_enabled(!device.is_empty(), egui::Button::new("Retry remote update"))
                .clicked()
            {
                self.run(ui, &["health", "--port", &port, "--retry", &device]);
            }
        });
        ui.collapsing("Operation history", |ui| {
            field(ui, "Device, action or result", &mut self.search);
            if ui.button("Search history").clicked() {
                let query = self.search.clone();
                self.run(ui, &["history", "--", &query]);
            }
        });
        self.recovery(ui, &port, &device);
    }
    fn recovery(&mut self, ui: &mut Ui, port: &str, device: &str) {
        ui.collapsing("Verify and restore backups", |ui| {
            self.backup_fields(ui, port, device)
        });
    }
    fn backup_fields(&mut self, ui: &mut Ui, port: &str, device: &str) {
        ui.label(
            "Use full paths. Snapshots and restores require new folders. Originals stay in place.",
        );
        field(ui, "Local source folder", &mut self.source);
        field(ui, "Remote folder on the computer above", &mut self.remote);
        let source = self.source.clone();
        let remote = self.remote.clone();
        if ui
            .add_enabled(
                !device.is_empty() && !source.is_empty() && !remote.is_empty(),
                egui::Button::new("Compare SHA-256 hashes"),
            )
            .clicked()
        {
            self.run(
                ui,
                &[
                    "backup", "compare", "--port", port, "--", device, &source, &remote,
                ],
            );
        }
        field(ui, "Local snapshot folder", &mut self.snapshot);
        let snap = self.snapshot.clone();
        ui.horizontal_wrapped(|ui| {
            if ui
                .add_enabled(
                    !source.is_empty() && !snap.is_empty(),
                    egui::Button::new("Create snapshot"),
                )
                .clicked()
            {
                self.run(ui, &["backup", "snapshot", "--", &source, &snap]);
            }
            if ui
                .add_enabled(!snap.is_empty(), egui::Button::new("Verify snapshot"))
                .clicked()
            {
                self.run(ui, &["backup", "verify", "--", &snap]);
            }
        });
        field(ui, "New restore folder", &mut self.destination);
        if ui
            .add_enabled(
                !snap.is_empty() && !self.destination.is_empty(),
                egui::Button::new("Restore verified copy"),
            )
            .clicked()
        {
            let out = self.destination.clone();
            self.run(ui, &["backup", "restore", "--", &snap, &out]);
        }
    }
}
fn field(ui: &mut Ui, label: &str, value: &mut String) {
    ui.add(
        egui::TextEdit::singleline(value)
            .hint_text(label)
            .desired_width(f32::INFINITY),
    );
}
