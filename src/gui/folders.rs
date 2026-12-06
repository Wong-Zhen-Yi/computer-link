//! Browsing a host's folders and files: choosing where sent files are saved,
//! choosing a folder for sync, or picking files and folders to download.

use std::collections::BTreeSet;

use anyhow::Result;
use eframe::egui::{self, Align, Align2, CursorIcon, Layout, Rect, RichText, Sense, Vec2, pos2};
use tokio::sync::oneshot;

use super::widgets::{self, Button, Icon, Kind};
use super::{Gui, Pick, theme};
use crate::proto::{FolderFiles, FolderList, RemoteFile};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Choose where sent files go on the host.
    SaveTo,
    /// Choose the remote folder for the open sync dialog.
    SyncFolder,
    /// Browse and download files or folders from the host.
    GetFiles,
}

type DirResult = Result<(FolderList, FolderFiles)>;

/// The remote file/folder browser dialog, browsing one host over Tailscale.
pub(super) struct Browser {
    device: String,
    mode: Mode,
    list: Option<FolderList>,
    files: Vec<RemoteFile>,
    /// Names selected inside the current folder (`GetFiles` mode).
    selected: BTreeSet<String>,
    /// Local destination folder for `GetFiles` mode; empty means received-files folder.
    pub(super) save_to: String,
    error: Option<String>,
    pending: Option<oneshot::Receiver<DirResult>>,
    /// A path typed into the window, on the host.
    typed: String,
}

impl Browser {
    fn new(device: String, mode: Mode) -> Self {
        Self {
            device,
            mode,
            list: None,
            files: Vec::new(),
            selected: BTreeSet::new(),
            save_to: String::new(),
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
        self.browser = Some(Browser::new(device, Mode::SaveTo));
        self.list_folders(ctx, start);
    }

    /// Opens the folder browser for the sync dialog's folder on `device`.
    pub(super) fn choose_sync_folder(
        &mut self,
        ctx: &egui::Context,
        device: String,
        start: Option<String>,
    ) {
        self.browser = Some(Browser::new(device, Mode::SyncFolder));
        self.list_folders(ctx, start);
    }

    /// Opens the remote file browser to download files or folders from `device`.
    pub(super) fn get_files_browser(&mut self, ctx: &egui::Context, device: String) {
        let start = self.send_folders.get(&device).cloned();
        self.browser = Some(Browser::new(device, Mode::GetFiles));
        self.list_folders(ctx, start);
    }

    fn list_folders(&mut self, ctx: &egui::Context, path: Option<String>) {
        let Some(browser) = &mut self.browser else {
            return;
        };
        browser.selected.clear();
        let (done, pending) = oneshot::channel();
        browser.pending = Some(pending);
        let device = browser.device.clone();
        let port = self.remote_port;
        let ctx = ctx.clone();
        self.rt.spawn(async move {
            let _ = done.send(crate::transfer::remote_dir(&device, port, path).await);
            ctx.request_repaint();
        });
    }

    pub(super) fn folder_window(&mut self, ctx: &egui::Context, me: &str) {
        let Some(browser) = &mut self.browser else {
            return;
        };
        if let Some(pending) = &mut browser.pending
            && let Ok(result) = pending.try_recv()
        {
            browser.pending = None;
            match result {
                Ok((list, files)) => {
                    browser.typed.clone_from(&list.path);
                    browser.list = Some(list);
                    browser.files = files.files;
                    browser.selected.clear();
                    browser.error = None;
                }
                Err(e) => browser.error = Some(format!("{e:#}")),
            }
        }
        let loading = browser.pending.is_some();
        let picking = self.picking.is_some();
        let mode = browser.mode;
        let mut close = false;
        let mut go = None;
        let mut chosen = None;
        let mut download: Option<Vec<String>> = None;
        let mut browse_local = false;
        let title = match mode {
            Mode::SyncFolder => format!("Choose a folder on {}", browser.device),
            Mode::SaveTo => format!("Save files on {}", browser.device),
            Mode::GetFiles => format!("Get files from {}", browser.device),
        };
        let dialog_width = if mode == Mode::GetFiles { 540.0 } else { 460.0 };
        let (_, dismissed) = widgets::dialog(ctx, "folder_browser", dialog_width, |ui| {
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
            let reserve = if mode == Mode::GetFiles { 340.0 } else { 300.0 };
            let height = (ctx.content_rect().height() - reserve).clamp(140.0, 320.0);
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
                                    let msg = if mode == Mode::GetFiles {
                                        "Reading files…"
                                    } else {
                                        "Reading folders…"
                                    };
                                    ui.label(RichText::new(msg).color(theme::MUTED));
                                });
                            }
                            None => {}
                            Some(list)
                                if list.folders.is_empty()
                                    && (mode != Mode::GetFiles || browser.files.is_empty()) =>
                            {
                                ui.add_space(8.0);
                                ui.horizontal(|ui| {
                                    ui.add_space(10.0);
                                    let empty = if mode == Mode::GetFiles {
                                        "This folder is empty."
                                    } else {
                                        "No folders inside."
                                    };
                                    ui.label(RichText::new(empty).color(theme::FAINT));
                                });
                            }
                            Some(list) => {
                                for name in &list.folders {
                                    if mode == Mode::GetFiles {
                                        let mut checked = browser.selected.contains(name);
                                        let open = selectable_folder_row(ui, name, &mut checked);
                                        if checked {
                                            browser.selected.insert(name.clone());
                                        } else {
                                            browser.selected.remove(name);
                                        }
                                        if open {
                                            go = Some(Some(join(&list.path, name)));
                                        }
                                    } else if folder_row(ui, name) {
                                        go = Some(Some(join(&list.path, name)));
                                    }
                                }
                                if mode == Mode::GetFiles {
                                    for file in &browser.files {
                                        let mut checked = browser.selected.contains(&file.name);
                                        selectable_file_row(ui, file, &mut checked);
                                        if checked {
                                            browser.selected.insert(file.name.clone());
                                        } else {
                                            browser.selected.remove(&file.name);
                                        }
                                    }
                                }
                            }
                        }
                    });
            });
            ui.add_space(4.0);
            if mode == Mode::GetFiles {
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 5.0;
                    ui.label(
                        RichText::new(&browser.device)
                            .font(theme::semibold(12.0))
                            .color(theme::TEXT),
                    );
                    widgets::icon(ui, Icon::Arrow, 12.0, theme::ACCENT);
                    ui.label(
                        RichText::new(me)
                            .font(theme::semibold(12.0))
                            .color(theme::TEXT),
                    );
                    ui.label(RichText::new("·").small().color(theme::FAINT));
                    let (dest_label, dest_color) = if browser.save_to.trim().is_empty() {
                        ("received-files folder".to_owned(), theme::FAINT)
                    } else {
                        (browser.save_to.clone(), theme::TEXT)
                    };
                    let hover = format!("Download from {} to {me}: {dest_label}", browser.device);
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.spacing_mut().item_spacing.x = 6.0;
                        if ui
                            .add_enabled(!picking, Button::new("Browse…").kind(Kind::Ghost))
                            .clicked()
                        {
                            browse_local = true;
                        }
                        if !browser.save_to.trim().is_empty()
                            && ui.add(Button::new("Default").kind(Kind::Ghost)).clicked()
                        {
                            browser.save_to.clear();
                        }
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(dest_label).small().color(dest_color),
                                )
                                .truncate(),
                            )
                            .on_hover_text(hover);
                        });
                    });
                });
                ui.add_space(4.0);
                let here = browser.list.as_ref().map(|l| l.path.clone());
                let count = browser.selected.len();
                let label = match count {
                    0 => "Get selected".to_owned(),
                    1 => "Get 1 item".to_owned(),
                    n => format!("Get {n} items"),
                };
                ui.horizontal(|ui| {
                    let get = Button::new(&label).kind(Kind::Primary);
                    if ui
                        .add_enabled(!loading && count > 0 && here.is_some(), get)
                        .on_disabled_hover_text("Select one or more files or folders above")
                        .clicked()
                        && let Some(dir) = &here
                    {
                        download = Some(
                            browser
                                .selected
                                .iter()
                                .map(|name| join(dir, name))
                                .collect(),
                        );
                    }
                    let all = Button::new("Get this folder").kind(Kind::Ghost);
                    if ui
                        .add_enabled(!loading && here.is_some(), all)
                        .on_hover_text("Download everything in the open folder")
                        .clicked()
                        && let Some(dir) = here
                    {
                        download = Some(vec![dir]);
                    }
                });
            } else {
                ui.horizontal(|ui| {
                    let here = browser.list.as_ref().map(|l| l.path.clone());
                    let save = Button::new(if mode == Mode::SyncFolder {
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
            }
        });
        let open = !(close || dismissed);
        let device = browser.device.clone();
        let save_to = Some(browser.save_to.trim().to_owned()).filter(|s| !s.is_empty());
        if browse_local {
            self.pick(ctx, Pick::GetDestination);
        }
        if let Some(paths) = download {
            if self.get_files(ctx, device, paths, save_to) {
                self.browser = None;
            }
            return;
        }
        if let Some(folder) = chosen {
            if mode == Mode::SyncFolder {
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
    let (rect, response) = widgets::row(ui, 30.0, Sense::click());
    let painter = ui.painter();
    if response.hovered() || response.has_focus() {
        painter.rect_filled(rect.shrink(2.0), egui::CornerRadius::same(6), theme::HOVER);
    }
    let square =
        Rect::from_center_size(pos2(rect.left() + 18.0, rect.center().y), Vec2::splat(15.0));
    widgets::paint_icon(painter, square, Icon::File, theme::FAINT);
    widgets::text(
        painter,
        pos2(rect.left() + 34.0, rect.center().y),
        Align2::LEFT_CENTER,
        format!("{name}/"),
        theme::regular(13.0),
        theme::TEXT,
        rect.width() - 44.0,
    );
    response.on_hover_cursor(CursorIcon::PointingHand).clicked()
}

/// A folder row in `GetFiles` mode: checkbox selects the folder for download,
/// clicking the folder name opens it. Returns whether to open it.
fn selectable_folder_row(ui: &mut egui::Ui, name: &str, selected: &mut bool) -> bool {
    let (rect, response) = widgets::row(ui, 30.0, Sense::hover());
    if response.hovered() || *selected {
        let fill = if *selected {
            theme::ACCENT_SOFT
        } else {
            theme::HOVER
        };
        ui.painter()
            .rect_filled(rect.shrink(2.0), egui::CornerRadius::same(6), fill);
    }
    let check_rect =
        Rect::from_center_size(pos2(rect.left() + 18.0, rect.center().y), Vec2::splat(20.0));
    let mut check_ui = ui.new_child(egui::UiBuilder::new().max_rect(check_rect));
    check_ui
        .checkbox(selected, "")
        .on_hover_text("Select this folder to download");

    let open_rect = Rect::from_min_max(pos2(rect.left() + 34.0, rect.top()), rect.right_bottom());
    let open = ui
        .interact(
            open_rect,
            ui.scope_id().with(("open_folder", name)),
            Sense::click(),
        )
        .on_hover_cursor(CursorIcon::PointingHand)
        .on_hover_text("Open folder");
    widgets::text(
        ui.painter(),
        pos2(rect.left() + 38.0, rect.center().y),
        Align2::LEFT_CENTER,
        format!("{name}/"),
        theme::semibold(13.0),
        theme::TEXT,
        rect.width() - 52.0,
    );
    open.clicked()
}

/// A file row in `GetFiles` mode: clicking toggles selection.
fn selectable_file_row(ui: &mut egui::Ui, file: &RemoteFile, selected: &mut bool) {
    let (rect, response) = widgets::row(ui, 30.0, Sense::click());
    if response.hovered() || *selected {
        let fill = if *selected {
            theme::ACCENT_SOFT
        } else {
            theme::HOVER
        };
        ui.painter()
            .rect_filled(rect.shrink(2.0), egui::CornerRadius::same(6), fill);
    }
    let check_rect =
        Rect::from_center_size(pos2(rect.left() + 18.0, rect.center().y), Vec2::splat(20.0));
    let mut check_ui = ui.new_child(egui::UiBuilder::new().max_rect(check_rect));
    let check_resp = check_ui.checkbox(selected, "");
    if response.clicked() && !check_resp.clicked() {
        *selected = !*selected;
    }
    let size_rect = widgets::text(
        ui.painter(),
        pos2(rect.right() - 12.0, rect.center().y),
        Align2::RIGHT_CENTER,
        crate::transfer::size(file.bytes),
        theme::regular(11.5),
        theme::FAINT,
        90.0,
    );
    widgets::text(
        ui.painter(),
        pos2(rect.left() + 38.0, rect.center().y),
        Align2::LEFT_CENTER,
        file.name.clone(),
        theme::regular(13.0),
        theme::TEXT,
        size_rect.left() - (rect.left() + 38.0) - 10.0,
    );
    response.on_hover_cursor(CursorIcon::PointingHand);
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
