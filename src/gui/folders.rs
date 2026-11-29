//! Choosing the folder on a host that sent files are saved in.

use anyhow::Result;
use eframe::egui::{self, RichText};
use tokio::sync::oneshot;

use super::{Gui, theme};
use crate::proto::FolderList;

/// The "Choose a folder" window, browsing one host's folders over Tailscale.
pub(super) struct Browser {
    device: String,
    list: Option<FolderList>,
    error: Option<String>,
    pending: Option<oneshot::Receiver<Result<FolderList>>>,
    /// A path typed into the window, on the host.
    typed: String,
}

impl Browser {
    pub(super) fn new(device: String) -> Self {
        Self {
            device,
            list: None,
            error: None,
            pending: None,
            typed: String::new(),
        }
    }
}

impl Gui {
    /// Opens the folder browser for `device`, starting in its chosen folder.
    pub(super) fn choose_folder(&mut self, ctx: &egui::Context, device: String) {
        let start = self.send_folders.get(&device).cloned();
        self.browser = Some(Browser::new(device));
        self.list_folders(ctx, start);
    }

    fn list_folders(&mut self, ctx: &egui::Context, path: Option<String>) {
        let Some(browser) = &mut self.browser else {
            return;
        };
        let (done, pending) = oneshot::channel();
        browser.pending = Some(pending);
        let device = browser.device.clone();
        let port = self.remote_port;
        let ctx = ctx.clone();
        self.rt.spawn(async move {
            let _ = done.send(crate::transfer::remote_folders(&device, port, path).await);
            ctx.request_repaint();
        });
    }

    pub(super) fn folder_window(&mut self, ctx: &egui::Context) {
        let Some(browser) = &mut self.browser else {
            return;
        };
        if let Some(pending) = &mut browser.pending
            && let Ok(result) = pending.try_recv()
        {
            browser.pending = None;
            match result {
                Ok(list) => {
                    browser.typed.clone_from(&list.path);
                    browser.list = Some(list);
                    browser.error = None;
                }
                Err(e) => browser.error = Some(format!("{e:#}")),
            }
        }
        let loading = browser.pending.is_some();
        let mut open = true;
        let mut go = None;
        let mut chosen = None;
        egui::Window::new(format!("Save files on {}", browser.device))
            .open(&mut open)
            .collapsible(false)
            .default_width(420.0)
            .default_height(420.0)
            .anchor(egui::Align2::CENTER_CENTER, egui::Vec2::ZERO)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let edit = ui.add(
                        egui::TextEdit::singleline(&mut browser.typed)
                            .hint_text("Folder on the host")
                            .desired_width(ui.available_width() - 48.0),
                    );
                    let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if ui.add_enabled(!loading, egui::Button::new("Go")).clicked() || enter {
                        go = Some(Some(browser.typed.trim().to_string()));
                    }
                });
                if let Some(list) = &browser.list {
                    ui.horizontal_wrapped(|ui| {
                        let up = ui.add_enabled(
                            !loading && list.parent.is_some(),
                            egui::Button::new("Up"),
                        );
                        if up.clicked() {
                            go = Some(list.parent.clone());
                        }
                        for place in &list.places {
                            let name = place_name(place);
                            let button = egui::Button::new(name).small();
                            if ui
                                .add_enabled(!loading, button)
                                .on_hover_text(place)
                                .clicked()
                            {
                                go = Some(Some(place.clone()));
                            }
                        }
                    });
                }
                if let Some(error) = &browser.error {
                    ui.colored_label(ui.visuals().error_fg_color, error);
                }
                ui.separator();
                let footer = 40.0;
                egui::ScrollArea::vertical()
                    .max_height((ui.available_height() - footer).max(120.0))
                    .auto_shrink([false, false])
                    .show(ui, |ui| match &browser.list {
                        _ if loading => {
                            ui.horizontal(|ui| {
                                ui.spinner();
                                ui.label("Reading folders…");
                            });
                        }
                        None => {}
                        Some(list) if list.folders.is_empty() => {
                            ui.label(RichText::new("No folders inside.").color(theme::FAINT));
                        }
                        Some(list) => {
                            for name in &list.folders {
                                let row = egui::Button::new(format!("{name}/")).frame(false);
                                if ui.add(row).clicked() {
                                    go = Some(Some(join(&list.path, name)));
                                }
                            }
                        }
                    });
                ui.separator();
                ui.horizontal(|ui| {
                    let here = browser.list.as_ref().map(|l| l.path.clone());
                    let use_it = egui::Button::new("Save here");
                    if ui.add_enabled(!loading && here.is_some(), use_it).clicked() {
                        chosen = here.map(Some);
                    }
                    if ui
                        .button("Use received-files folder")
                        .on_hover_text(
                            "The folder set in the host's own settings, Downloads unless changed",
                        )
                        .clicked()
                    {
                        chosen = Some(None);
                    }
                });
            });
        let device = browser.device.clone();
        if let Some(folder) = chosen {
            match folder {
                Some(folder) => self.send_folders.insert(device, folder),
                None => self.send_folders.remove(&device),
            };
            self.browser = None;
        } else if !open {
            self.browser = None;
        } else if let Some(path) = go {
            self.list_folders(ctx, path.filter(|p| !p.is_empty()));
        }
    }
}

/// `name` inside `dir`, using the separator the host's path already uses.
fn join(dir: &str, name: &str) -> String {
    let sep = if dir.contains('\\') && !dir.contains('/') {
        '\\'
    } else {
        '/'
    };
    if dir.ends_with(sep) {
        format!("{dir}{name}")
    } else {
        format!("{dir}{sep}{name}")
    }
}

/// The last part of a host path, for a shortcut button.
fn place_name(path: &str) -> &str {
    path.trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .filter(|n| !n.is_empty())
        .unwrap_or(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn joins_host_paths() {
        assert_eq!(join("/home/me", "Work"), "/home/me/Work");
        assert_eq!(join("/", "home"), "/home");
        assert_eq!(join(r"C:\Users\me", "Work"), r"C:\Users\me\Work");
        assert_eq!(join(r"C:\", "Users"), r"C:\Users");
        assert_eq!(place_name("/home/me/Downloads"), "Downloads");
        assert_eq!(place_name(r"C:\Users\me"), "me");
        assert_eq!(place_name("/"), "/");
    }
}
