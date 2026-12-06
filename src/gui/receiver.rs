//! The Get lane's contents in the File transfers card: where received files
//! land on this computer, files arriving now, and recently verified files.

use std::path::{Path, PathBuf};
use std::time::Instant;

use eframe::egui::{self, Align, Layout, RichText, Ui};

use super::widgets::{self, Button, Icon, Kind};
use super::{RecentReceived, files, theme};

/// What the Get lane asked for this frame. Applied after drawing.
#[derive(Default)]
pub(super) struct ReceiverActions {
    pub(super) open_path: Option<PathBuf>,
    pub(super) pick_received: bool,
    pub(super) reset_received: bool,
    pub(super) clear_recent: bool,
}

/// This computer's received-files folder and whether it is the default.
pub(super) fn received_folder(configured: Option<&Path>) -> (PathBuf, bool) {
    match configured {
        Some(dir) => (dir.to_path_buf(), false),
        None => (
            crate::transfer::downloads().unwrap_or_else(|_| PathBuf::from("Downloads")),
            true,
        ),
    }
}

/// One line under the folder: free space, or why nothing can arrive.
pub(super) fn status_line(ui: &mut Ui, hosting: bool, folder: &Path) {
    let (text, color) = if !hosting {
        ("Start hosting to receive files".to_owned(), theme::AMBER)
    } else {
        match crate::transfer::available_space(folder) {
            Some(free) => (
                format!("{} free · existing files kept", crate::transfer::size(free)),
                theme::FAINT,
            ),
            None => ("Existing files are kept".to_owned(), theme::FAINT),
        }
    };
    let response = ui.add(egui::Label::new(RichText::new(text).small().color(color)).truncate());
    if !hosting {
        response.on_hover_text(
            "This computer isn't hosting, so other devices can't send files to it. \
             Turn on hosting in This computer.",
        );
    } else {
        response.on_hover_text("Received files are checked with SHA-256");
    }
}

/// The recently received files to show: those from `target`, or from any
/// device when none came from it, so nothing that arrived is hidden.
pub(super) fn relevant<'a>(target: &str, recent: &'a [RecentReceived]) -> Vec<&'a RecentReceived> {
    let matched: Vec<_> = recent
        .iter()
        .filter(|r| target.is_empty() || r.peer.eq_ignore_ascii_case(target))
        .take(6)
        .collect();
    if matched.is_empty() {
        recent.iter().take(4).collect()
    } else {
        matched
    }
}

/// Files arriving now, then recently verified ones. Returns false when there
/// was nothing to list.
pub(super) fn received_list(
    ui: &mut Ui,
    incoming: &[&crate::transfer::ActiveTransfer],
    recent: &[&RecentReceived],
    actions: &mut ReceiverActions,
) -> bool {
    if incoming.is_empty() && recent.is_empty() {
        return false;
    }
    ui.spacing_mut().item_spacing.y = 6.0;
    for transfer in incoming {
        incoming_row(ui, transfer);
    }
    if !recent.is_empty() {
        ui.horizontal(|ui| {
            ui.set_width(ui.available_width());
            ui.label(RichText::new("Received").small().color(theme::MUTED));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui
                    .add(Button::new("Clear").kind(Kind::Ghost).height(20.0))
                    .on_hover_text("Clear the list. The files stay where they are.")
                    .clicked()
                {
                    actions.clear_recent = true;
                }
            });
        });
    }
    for item in recent {
        recent_row(ui, item, actions);
    }
    true
}

fn incoming_row(ui: &mut Ui, transfer: &crate::transfer::ActiveTransfer) {
    let pct = transfer
        .done
        .saturating_mul(100)
        .checked_div(transfer.total)
        .map_or(0, |p| p.min(100) as u8);
    let mut meta = vec![format!("{pct}%")];
    if transfer.bytes_per_sec > 0 {
        meta.push(format!(
            "{}/s",
            crate::transfer::size(transfer.bytes_per_sec)
        ));
    }
    if let Some(secs) = transfer.eta_secs {
        meta.push(crate::transfer::format_eta(secs));
    }
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        widgets::tile(ui, Icon::Down, 24.0, theme::ACCENT_SOFT, theme::ACCENT);
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 3.0;
            ui.add(egui::Label::new(RichText::new(&transfer.file).color(theme::TEXT)).truncate())
                .on_hover_text(format!("From {} into {}", transfer.peer, transfer.folder));
            files::paint_progress_bar(ui, pct, theme::ACCENT);
            ui.add(
                egui::Label::new(RichText::new(meta.join(" · ")).small().color(theme::ACCENT))
                    .truncate(),
            );
        });
    });
}

fn recent_row(ui: &mut Ui, item: &RecentReceived, actions: &mut ReceiverActions) {
    let age = format_age(item.finished_at);
    let meta = if item.bytes > 0 {
        format!("{} · verified · {age}", crate::transfer::size(item.bytes))
    } else {
        format!("verified · {age}")
    };
    ui.horizontal(|ui| {
        ui.set_width(ui.available_width());
        ui.spacing_mut().item_spacing.x = 8.0;
        widgets::tile(ui, Icon::Check, 24.0, theme::GREEN_SOFT, theme::GREEN);
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if ui
                .add(Button::icon_only(Icon::Folder, "Show in folder").height(24.0))
                .on_hover_text(format!("Show in {}", item.folder))
                .clicked()
            {
                actions.open_path = Some(PathBuf::from(&item.folder));
            }
            ui.with_layout(Layout::top_down(Align::Min), |ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                let name = ui
                    .add(
                        egui::Label::new(RichText::new(&item.file).color(theme::TEXT))
                            .truncate()
                            .sense(egui::Sense::click()),
                    )
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .on_hover_text(format!("Open {} (from {})", item.file, item.peer));
                if name.clicked() {
                    let file = PathBuf::from(&item.folder).join(&item.file);
                    actions.open_path = Some(if file.exists() {
                        file
                    } else {
                        PathBuf::from(&item.folder)
                    });
                }
                ui.add(
                    egui::Label::new(RichText::new(meta).small().color(theme::GREEN)).truncate(),
                );
            });
        });
    });
}

fn format_age(at: Instant) -> String {
    let secs = at.elapsed().as_secs();
    if secs < 45 {
        "just now".into()
    } else if secs < 3600 {
        format!("{} m ago", secs / 60)
    } else if secs < 86_400 {
        format!("{} h ago", secs / 3600)
    } else {
        format!("{} d ago", secs / 86_400)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{Rect, vec2};

    fn texts(add: impl FnMut(&mut Ui)) -> Vec<String> {
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        let mut output = ctx.run_ui(
            egui::RawInput {
                screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(260.0, 400.0))),
                ..Default::default()
            },
            add,
        );
        output.textures_delta.clear();
        output
            .shapes
            .iter()
            .filter_map(|shape| match &shape.shape {
                egui::Shape::Text(t) => Some(t.galley.job.text.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn received_list_shows_progress_and_verified_files() {
        let transfers = [crate::transfer::ActiveTransfer {
            id: 7,
            direction: crate::transfer::Direction::Incoming,
            peer: "desk".into(),
            file: "scene-02.mov".into(),
            folder: r"D:\Received\renders".into(),
            done: 620 * 1024 * 1024,
            total: 1000 * 1024 * 1024,
            bytes_per_sec: 94 * 1024 * 1024,
            eta_secs: Some(20),
        }];
        let recent = [RecentReceived {
            peer: "desk".into(),
            file: "intro.mp4".into(),
            folder: r"D:\Received\renders".into(),
            bytes: 1200 * 1024 * 1024,
            finished_at: Instant::now(),
        }];
        let texts = texts(|ui| {
            let incoming: Vec<_> = transfers.iter().collect();
            let recent: Vec<_> = recent.iter().collect();
            received_list(ui, &incoming, &recent, &mut ReceiverActions::default());
        });
        let has = |s: &str| texts.iter().any(|t| t.contains(s));
        assert!(
            has("62%") && has("94.0 MB/s") && has("about 20 s left"),
            "{texts:?}"
        );
        assert!(has("verified · just now"), "{texts:?}");
    }

    #[test]
    fn status_line_warns_when_hosting_is_off() {
        let texts = texts(|ui| status_line(ui, false, Path::new("/tmp")));
        assert!(texts.iter().any(|t| t == "Start hosting to receive files"));
    }

    #[test]
    fn relevant_falls_back_to_every_device() {
        let item = |peer: &str| RecentReceived {
            peer: peer.into(),
            file: "a".into(),
            folder: "/tmp".into(),
            bytes: 1,
            finished_at: Instant::now(),
        };
        let recent = [item("laptop"), item("desk")];
        assert_eq!(relevant("desk", &recent).len(), 1);
        assert_eq!(relevant("phone", &recent).len(), 2);
    }
}
