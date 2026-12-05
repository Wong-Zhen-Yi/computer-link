//! Choosing a folder on a host: where sent files are saved, or the folder a
//! sync uses.

use anyhow::Result;
use eframe::egui::{self, RichText};
use tokio::sync::oneshot;

use super::widgets::{self, Button, Icon, Kind};
use super::{Gui, theme};
use crate::proto::FolderList;

/// The "Save files on" dialog, browsing one host's folders over Tailscale.
pub(super) struct Browser {
    device: String,
    /// Chooses the folder for the open sync dialog, not for sent files.
    for_sync: bool,
    list: Option<FolderList>,
    error: Option<String>,
    pending: Option<oneshot::Receiver<Result<FolderList>>>,
    /// A path typed into the window, on the host.
    typed: String,
}

impl Browser {
    pub(super) fn new(device: String, for_sync: bool) -> Self {
        Self {
            device,
            for_sync,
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
        self.browser = Some(Browser::new(device, false));
        self.list_folders(ctx, start);
    }

    /// Opens the folder browser for the sync dialog's folder on `device`.
    pub(super) fn choose_sync_folder(
        &mut self,
        ctx: &egui::Context,
        device: String,
        start: Option<String>,
    ) {
        self.browser = Some(Browser::new(device, true));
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
        let mut close = false;
        let mut go = None;
        let mut chosen = None;
        let title = if browser.for_sync {
            format!("Choose a folder on {}", browser.device)
        } else {
            format!("Save files on {}", browser.device)
        };
        let for_sync = browser.for_sync;
        let (_, dismissed) = widgets::dialog(ctx, "folder_browser", 460.0, |ui| {
            close = widgets::dialog_header(ui, &title, true);
            ui.horizontal(|ui| {
                let button = Button::new("Go");
                let width = ui.available_width() - button.width(ui) - ui.spacing().item_spacing.x;
                let edit = ui.add(
                    egui::TextEdit::singleline(&mut browser.typed)
                        .hint_text("Folder on the host")
                        .font(theme::mono(12.5))
                        .margin(egui::Margin::symmetric(8, 6))
                        .desired_width(width),
                );
                let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                if ui.add_enabled(!loading, button).clicked() || enter {
                    go = Some(Some(browser.typed.trim().to_string()));
                }
            });
            if let Some(list) = &browser.list {
                ui.horizontal_wrapped(|ui| {
                    ui.spacing_mut().item_spacing.x = 4.0;
                    let up = Button::new("Up")
                        .icon(Icon::Up)
                        .kind(Kind::Ghost)
                        .height(26.0);
                    let up = ui
                        .add_enabled(!loading && list.parent.is_some(), up)
                        .on_hover_text("The folder this one is in");
                    if up.clicked() {
                        go = Some(list.parent.clone());
                    }
                    for place in &list.places {
                        let kind = if list.path == *place {
                            Kind::Outline
                        } else {
                            Kind::Ghost
                        };
                        let button = Button::new(place_name(place)).kind(kind).height(26.0);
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
                let text = RichText::new(error).color(theme::RED);
                ui.add(egui::Label::new(text).wrap());
            }
            // A fixed height, so the dialog doesn't jump as folders load.
            let height = (ctx.content_rect().height() - 300.0).clamp(140.0, 320.0);
            widgets::surface().show(ui, |ui| {
                egui::ScrollArea::vertical()
                    .min_scrolled_height(height)
                    .max_height(height)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.spacing_mut().item_spacing.y = 0.0;
                        match &browser.list {
                            _ if loading => {
                                ui.add_space(8.0);
                                ui.horizontal(|ui| {
                                    ui.add_space(10.0);
                                    ui.spinner();
                                    ui.label(RichText::new("Reading folders…").color(theme::MUTED));
                                });
                            }
                            None => {}
                            Some(list) if list.folders.is_empty() => {
                                ui.add_space(8.0);
                                ui.horizontal(|ui| {
                                    ui.add_space(10.0);
                                    ui.label(
                                        RichText::new("No folders inside.").color(theme::FAINT),
                                    );
                                });
                            }
                            Some(list) => {
                                for name in &list.folders {
                                    if folder_row(ui, name) {
                                        go = Some(Some(join(&list.path, name)));
                                    }
                                }
                            }
                        }
                    });
            });
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let here = browser.list.as_ref().map(|l| l.path.clone());
                let save = Button::new(if for_sync {
                    "Use this folder"
                } else {
                    "Save here"
                })
                .kind(Kind::Primary);
                if ui
                    .add_enabled(!loading && here.is_some(), save)
                    .on_hover_text(here.clone().unwrap_or_default())
                    .clicked()
                {
                    chosen = here.map(Some);
                }
                let default = Button::new("Use received-files folder").kind(Kind::Ghost);
                if ui
                    .add(default)
                    .on_hover_text(
                        "The folder set in the host's own settings, Downloads unless changed",
                    )
                    .clicked()
                {
                    chosen = Some(None);
                }
            });
        });
        let open = !(close || dismissed);
        let device = browser.device.clone();
        if let Some(folder) = chosen {
            if for_sync {
                if let Some(dialog) = &mut self.sync_dialog {
                    dialog.remote = folder.unwrap_or_default();
                }
                self.browser = None;
                return;
            }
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

/// One folder in the list, the full width of it. Returns whether it was
/// clicked.
fn folder_row(ui: &mut egui::Ui, name: &str) -> bool {
    let (rect, response) = widgets::row(ui, 30.0, egui::Sense::click());
    let painter = ui.painter();
    if response.hovered() || response.has_focus() {
        painter.rect_filled(rect.shrink(2.0), egui::CornerRadius::same(6), theme::HOVER);
    }
    let square = egui::Rect::from_center_size(
        egui::pos2(rect.left() + 18.0, rect.center().y),
        egui::Vec2::splat(15.0),
    );
    widgets::paint_icon(painter, square, Icon::File, theme::FAINT);
    widgets::text(
        painter,
        egui::pos2(rect.left() + 34.0, rect.center().y),
        egui::Align2::LEFT_CENTER,
        format!("{name}/"),
        theme::regular(13.0),
        theme::TEXT,
        rect.width() - 44.0,
    );
    response
        .on_hover_cursor(egui::CursorIcon::PointingHand)
        .clicked()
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
        assert_eq!(place_name(r"C:\"), "C:");
        assert_eq!(place_name(r"D:\"), "D:");
        assert_eq!(place_name("/Volumes/External"), "External");
        assert_eq!(place_name("/mnt/data"), "data");
        assert_eq!(place_name("/"), "/");
    }
}
