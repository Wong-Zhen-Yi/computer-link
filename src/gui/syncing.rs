//! The "Sync a folder" dialog: every `cl sync` option, with a preview of
//! what a sync would change.

use std::path::PathBuf;

use anyhow::Result;
use eframe::egui::{self, RichText};
use tokio::sync::oneshot;

use super::widgets::{self, Button, Kind};
use super::{Gui, Pick, theme};
use crate::sync;

/// What a dry run found.
struct Preview {
    summary: String,
    events: Vec<String>,
    failed: Vec<String>,
}

pub(super) struct SyncDialog {
    pub(super) device: String,
    pull: bool,
    pub(super) local: String,
    /// The folder on the device. Empty means its received-files folder.
    pub(super) remote: String,
    delete: bool,
    watch: bool,
    /// Names to leave out, separated by commas.
    exclude: String,
    previewing: Option<oneshot::Receiver<Result<Preview>>>,
    preview: Option<Result<Preview, String>>,
}

impl SyncDialog {
    pub(super) fn new(device: String, local: Option<PathBuf>) -> Self {
        Self {
            device,
            pull: false,
            local: local.map(|p| p.display().to_string()).unwrap_or_default(),
            remote: String::new(),
            delete: false,
            watch: false,
            exclude: String::new(),
            previewing: None,
            preview: None,
        }
    }

    fn excluded(&self) -> Vec<String> {
        self.exclude
            .split(',')
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .map(str::to_owned)
            .collect()
    }

    /// `cl sync` arguments for these choices, with `--dry-run` for a preview.
    fn args(&self, port: u16, route: crate::lan::Route) -> Vec<String> {
        let mut args = vec![
            "sync".to_string(),
            self.device.clone(),
            "--port".into(),
            port.to_string(),
            format!("--via={}", route.as_arg()),
        ];
        if self.pull {
            args.push("--pull".into());
        }
        if self.delete {
            args.push("--delete".into());
        }
        if self.watch {
            args.push("--watch".into());
        }
        for name in self.excluded() {
            args.push(format!("--exclude={name}"));
        }
        args.push("--".into());
        args.push(self.local.trim().to_owned());
        let remote = self.remote.trim();
        if !remote.is_empty() {
            args.push(remote.to_owned());
        }
        args
    }

    fn options(&self, port: u16, route: crate::lan::Route) -> Result<sync::Options> {
        let job = sync::Job {
            delete: self.delete,
            dry_run: true,
            exclude: self.excluded(),
            ..Default::default()
        };
        let remote = Some(self.remote.trim()).filter(|r| !r.is_empty());
        sync::Options::new(
            self.device.clone(),
            port,
            route,
            std::path::Path::new(self.local.trim()),
            remote,
            self.pull,
            job,
        )
    }
}

impl Gui {
    pub(super) fn sync_window(&mut self, ctx: &egui::Context, me: &str) {
        let Some(dialog) = &mut self.sync_dialog else {
            return;
        };
        if let Some(pending) = &mut dialog.previewing
            && let Ok(result) = pending.try_recv()
        {
            dialog.previewing = None;
            dialog.preview = Some(result.map_err(|e| format!("{e:#}")));
        }
        let previewing = dialog.previewing.is_some();
        let picking = self.picking.is_some();
        let device = dialog.device.clone();
        let mut close = false;
        let mut preview = false;
        let mut start = false;
        let mut browse_local = false;
        let mut browse_remote = false;
        let before = (
            dialog.pull,
            dialog.local.clone(),
            dialog.remote.clone(),
            dialog.delete,
            dialog.exclude.clone(),
        );
        let (_, dismissed) = widgets::dialog(ctx, "sync_folder", 520.0, |ui| {
            close = widgets::dialog_header(ui, &format!("Sync a folder with {device}"), true);
            let lead = "The destination ends up with the source's files: new and changed ones \
                        are copied over. Changes made only at the destination are overwritten, \
                        and never copied back.";
            ui.add(egui::Label::new(RichText::new(lead).small().color(theme::MUTED)).wrap());
            ui.add_space(4.0);
            let send = format!("{me} → {device}");
            let get = format!("{device} → {me}");
            widgets::segmented(
                ui,
                &mut dialog.pull,
                &[
                    (
                        false,
                        send.as_str(),
                        "Copy this computer's folder to the device",
                    ),
                    (
                        true,
                        get.as_str(),
                        "Copy the device's folder to this computer",
                    ),
                ],
            );
            ui.add_space(4.0);
            ui.label(RichText::new("Folder on this computer").color(theme::MUTED));
            ui.horizontal(|ui| {
                let button = Button::new("Browse…");
                let width = ui.available_width() - button.width(ui) - ui.spacing().item_spacing.x;
                ui.add(
                    egui::TextEdit::singleline(&mut dialog.local)
                        .hint_text(if dialog.pull {
                            "Where to copy it, created when missing"
                        } else {
                            "The folder to copy"
                        })
                        .desired_width(width),
                );
                if ui.add_enabled(!picking, button).clicked() {
                    browse_local = true;
                }
            });
            ui.label(RichText::new(format!("Folder on {device}")).color(theme::MUTED));
            ui.horizontal(|ui| {
                let button = Button::new("Choose…");
                let width = ui.available_width() - button.width(ui) - ui.spacing().item_spacing.x;
                let hint = if dialog.pull {
                    "Required: the folder to copy"
                } else {
                    "Its received-files folder, in a folder of the same name"
                };
                ui.add(
                    egui::TextEdit::singleline(&mut dialog.remote)
                        .hint_text(hint)
                        .desired_width(width),
                );
                if ui
                    .add(button)
                    .on_hover_text("Browse the device's folders")
                    .clicked()
                {
                    browse_remote = true;
                }
            });
            ui.add_space(2.0);
            ui.add(widgets::switch(
                &mut dialog.delete,
                "Delete what the source doesn't have",
            ))
            .on_hover_text("Also remove files from the destination that the source doesn't have");
            ui.add(widgets::switch(
                &mut dialog.watch,
                "Keep syncing whenever the source changes",
            ))
            .on_hover_text("Runs until you stop it in the sessions list");
            ui.horizontal(|ui| {
                ui.label(RichText::new("Leave out").color(theme::MUTED));
                ui.add(
                    egui::TextEdit::singleline(&mut dialog.exclude)
                        .hint_text("Names, separated by commas. * and ? are wildcards")
                        .desired_width(f32::INFINITY),
                )
                .on_hover_text("Files and folders with these names are skipped on both sides");
            });
            match &dialog.preview {
                _ if previewing => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label(RichText::new("Comparing the folders…").color(theme::MUTED));
                    });
                }
                None => {}
                Some(Err(e)) => {
                    ui.add(egui::Label::new(RichText::new(e).color(theme::RED)).wrap());
                }
                Some(Ok(found)) => {
                    ui.label(RichText::new(&found.summary).font(theme::semibold(13.0)));
                    if !found.events.is_empty() || !found.failed.is_empty() {
                        widgets::surface().inner_margin(8.0).show(ui, |ui| {
                            egui::ScrollArea::vertical()
                                .max_height(160.0)
                                .auto_shrink([false, true])
                                .show(ui, |ui| {
                                    for line in &found.events {
                                        ui.label(
                                            RichText::new(line)
                                                .font(theme::mono(11.5))
                                                .color(theme::MUTED),
                                        );
                                    }
                                    for line in &found.failed {
                                        ui.label(
                                            RichText::new(line)
                                                .font(theme::mono(11.5))
                                                .color(theme::RED),
                                        );
                                    }
                                });
                        });
                    }
                }
            }
            ui.add_space(4.0);
            let ready = !dialog.local.trim().is_empty()
                && !(dialog.pull && dialog.remote.trim().is_empty());
            ui.horizontal(|ui| {
                let label = if dialog.watch {
                    "Start syncing"
                } else {
                    "Sync"
                };
                let go = Button::new(label).kind(Kind::Primary);
                if ui
                    .add_enabled(ready, go)
                    .on_disabled_hover_text("Fill in the folders first")
                    .clicked()
                {
                    start = true;
                }
                let check = Button::new("Preview changes");
                if ui
                    .add_enabled(ready && !previewing, check)
                    .on_hover_text("List what a sync would change, and change nothing")
                    .clicked()
                {
                    preview = true;
                }
            });
        });
        let after = (
            dialog.pull,
            dialog.local.clone(),
            dialog.remote.clone(),
            dialog.delete,
            dialog.exclude.clone(),
        );
        if before != after {
            // A preview of other choices would mislead.
            dialog.preview = None;
            dialog.previewing = None;
        }
        if preview {
            match dialog.options(self.remote_port, self.route) {
                Ok(options) => {
                    let (done, result) = oneshot::channel();
                    let ctx = ctx.clone();
                    self.rt.spawn(async move {
                        let report = sync::once(&options).await.map(|r| Preview {
                            summary: r.summary,
                            events: r.done.events,
                            failed: r.failed,
                        });
                        let _ = done.send(report);
                        ctx.request_repaint();
                    });
                    dialog.previewing = Some(result);
                    dialog.preview = None;
                }
                Err(e) => dialog.preview = Some(Err(format!("{e:#}"))),
            }
        }
        if start {
            let args = dialog.args(self.remote_port, self.route);
            let pull = dialog.pull;
            let destination = if pull {
                dialog.local.trim().to_owned()
            } else {
                let remote = dialog.remote.trim();
                if remote.is_empty() {
                    "received-files folder".to_owned()
                } else {
                    remote.to_owned()
                }
            };
            let label = device.clone();
            if self.open_process(&args, label, "Folder sync", "Connecting…", ctx) {
                if let Some(session) = self.sessions.last() {
                    let mut st = session.proc.status.lock().unwrap();
                    st.transfer = Some(super::TransferStatus {
                        pull,
                        remote: device,
                        destination,
                        ..Default::default()
                    });
                }
                self.sync_dialog = None;
            }
            return;
        }
        let remote = Some(dialog.remote.trim().to_owned()).filter(|r| !r.is_empty());
        if browse_local {
            self.pick(ctx, Pick::SyncFolder);
        }
        if browse_remote {
            self.choose_sync_folder(ctx, device, remote);
        }
        // The folder browser opens over this dialog, and a click in it
        // isn't a click beside this one.
        if close || (dismissed && self.browser.is_none() && !browse_remote) {
            self.sync_dialog = None;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lan::Route;

    #[test]
    fn builds_sync_arguments() {
        let mut dialog = SyncDialog::new("studio".into(), Some("/home/me/Photos".into()));
        dialog.pull = true;
        dialog.delete = true;
        dialog.remote = "~/Pictures".into();
        dialog.exclude = "*.tmp, .cache,".into();
        assert_eq!(
            dialog.args(47820, Route::Lan),
            [
                "sync",
                "studio",
                "--port",
                "47820",
                "--via=lan",
                "--pull",
                "--delete",
                "--exclude=*.tmp",
                "--exclude=.cache",
                "--",
                "/home/me/Photos",
                "~/Pictures",
            ]
        );
    }
}
