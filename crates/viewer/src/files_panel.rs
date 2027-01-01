//! The panel next to the picture that shows the other computer's files.

use std::future::Future;
use std::path::PathBuf;

use cleandesk_files::readable;
use cleandesk_proto::{Entry, Listing};
use eframe::egui::{self, Align, Layout, RichText, Ui, vec2};

use crate::files::{Files, Status, Transfer};

const ROW: f32 = 30.0;

/// `may_send` is whether the user has control. Returns whether they want to close it.
pub(crate) fn show(ui: &mut Ui, files: &Files, may_send: bool, frame: &eframe::Frame) -> bool {
    let view = files.view();
    let mut close = false;
    ui.add_space(6.0);
    ui.horizontal(|ui| {
        let home = ui.button("Home").on_hover_text("The folder of the user who is signed in");
        if home.clicked() {
            files.open(None);
        }
        if ui.add_enabled(view.listing.parent.is_some(), egui::Button::new("Up")).clicked() {
            files.open(view.listing.parent.clone());
        }
        if ui.button("Refresh").clicked() {
            files.open((!view.listing.separator.is_empty()).then(|| view.listing.path.clone()));
        }
        if view.loading {
            ui.spinner();
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| close = ui.button("Close").clicked());
    });
    // The end says more than the beginning, and is what a narrow panel would cut off.
    let path = if view.listing.path.is_empty() { "Drives".into() } else { readable(&view.listing.path) };
    ui.add(egui::Label::new(RichText::new(path).strong()).wrap());
    if view.stuck {
        // A Mac does this for some folders. It is visible in the picture.
        let text = "Still waiting. The computer may be asking on its screen whether to allow this.";
        ui.colored_label(ui.visuals().warn_fg_color, text);
    } else if let Some(error) = &view.error {
        ui.colored_label(ui.visuals().warn_fg_color, error);
    }
    let transfers_height = ui.available_height() * 0.4;
    egui::Panel::bottom("transfers").show(ui, |ui| {
        ui.add_space(6.0);
        show_sending(ui, files, &view.listing, view.choosing, may_send, frame);
        show_transfers(ui, files, &view.transfers, transfers_height);
        ui.add_space(6.0);
    });
    show_entries(ui, files, &view.listing);
    close
}

fn show_entries(ui: &mut Ui, files: &Files, listing: &Listing) {
    if listing.entries.is_empty() && !listing.separator.is_empty() {
        ui.weak("This folder is empty.");
    }
    if listing.incomplete {
        ui.weak(format!("Only {} of the items are listed.", listing.entries.len()));
    }
    // The position belongs to the folder.
    let area = egui::ScrollArea::vertical().id_salt(&listing.path).auto_shrink(false);
    area.show_rows(ui, ROW, listing.entries.len(), |ui, rows| {
        for entry in &listing.entries[rows] {
            show_entry(ui, files, listing, entry);
        }
    });
}

fn show_entry(ui: &mut Ui, files: &Files, listing: &Listing, entry: &Entry) {
    ui.allocate_ui_with_layout(vec2(ui.available_width(), ROW), Layout::right_to_left(Align::Center), |ui| {
        let is_drive = listing.path.is_empty();
        if !is_drive && ui.button("Download").clicked() {
            files.download(listing.path_of(&entry.name), entry.name.clone());
        }
        if !entry.folder {
            ui.weak(size(entry.size));
        }
        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
            if entry.folder {
                let name = egui::Button::new(format!("📁 {}", readable(&entry.name))).frame(false).truncate();
                if ui.add(name).on_hover_cursor(egui::CursorIcon::PointingHand).clicked() {
                    files.open(Some(listing.path_of(&entry.name)));
                }
            } else {
                ui.add(egui::Label::new(readable(&entry.name)).truncate());
            }
        });
    });
}

fn show_sending(
    ui: &mut Ui,
    files: &Files,
    listing: &Listing,
    choosing: bool,
    may_send: bool,
    frame: &eframe::Frame,
) {
    // Not into the list of drives, and not before a folder is shown.
    ui.add_enabled_ui(may_send && !listing.path.is_empty() && !choosing, |ui| {
        ui.horizontal(|ui| {
            let dialog = || rfd::AsyncFileDialog::new().set_parent(frame);
            let button = |ui: &mut Ui, text| {
                let button = ui.button(text);
                if may_send {
                    return button;
                }
                button.on_disabled_hover_text("Only whoever controls this computer can send files there.")
            };
            if button(ui, "Send files here").clicked() {
                files.choose(paths(dialog().pick_files()), listing.path.clone());
            }
            if button(ui, "Send a folder here").clicked() {
                files.choose(paths(dialog().pick_folders()), listing.path.clone());
            }
        });
    });
}

async fn paths(choice: impl Future<Output = Option<Vec<rfd::FileHandle>>>) -> Vec<PathBuf> {
    choice.await.unwrap_or_default().iter().map(|file| file.path().to_owned()).collect()
}

fn show_transfers(ui: &mut Ui, files: &Files, transfers: &[Transfer], max_height: f32) {
    if transfers.is_empty() {
        ui.weak("Downloads are saved in your Downloads folder.");
        return;
    }
    egui::ScrollArea::vertical().id_salt("transfers").max_height(max_height).show(ui, |ui| {
        // The newest first.
        for transfer in transfers.iter().rev() {
            show_transfer(ui, files, transfer);
        }
    });
    if transfers.iter().any(|transfer| transfer.status.is_over()) && ui.button("Clear finished").clicked() {
        files.clear();
    }
}

fn show_transfer(ui: &mut Ui, files: &Files, transfer: &Transfer) {
    let direction = if transfer.upload { "Sending" } else { "Downloading" };
    ui.horizontal(|ui| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if !transfer.status.is_over() && ui.button("Cancel").clicked() {
                files.cancel(transfer.id);
            }
            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                let text = match &transfer.status {
                    Status::Done(_) if transfer.upload => format!("Sent {}", transfer.name),
                    Status::Done(_) => format!("Downloaded {}", transfer.name),
                    Status::Failed(_) => format!("{direction} {} failed", transfer.name),
                    _ => format!("{direction} {}", transfer.name),
                };
                ui.add(egui::Label::new(text).truncate());
            });
        });
    });
    match &transfer.status {
        Status::Waiting => _ = ui.weak("Waiting"),
        Status::Running(progress) => {
            ui.add(egui::ProgressBar::new(progress.fraction()).desired_height(8.0));
            ui.weak(format!("{} of {}", size(progress.done), size(progress.total.max(progress.done))));
        }
        Status::Done(None) => {}
        Status::Done(Some(note)) | Status::Failed(note) => {
            ui.colored_label(ui.visuals().warn_fg_color, note);
        }
    }
}

fn size(bytes: u64) -> String {
    let mut value = bytes as f64;
    let mut unit = "bytes";
    for next in ["KB", "MB", "GB", "TB"] {
        // Not 1000, which would show as "1000 KB" rather than "1.0 MB".
        if value < 999.5 {
            break;
        }
        value /= 1000.0;
        unit = next;
    }
    let decimals = usize::from(unit != "bytes" && value < 9.95);
    format!("{value:.decimals$} {unit}")
}

#[cfg(test)]
mod tests {
    use cleandesk_files::Progress;

    use super::*;

    #[test]
    fn sizes() {
        for (bytes, text) in [
            (0, "0 bytes"),
            (999, "999 bytes"),
            (1500, "1.5 KB"),
            (12_345, "12 KB"),
            (999_999, "1.0 MB"),
            (3_000_000_000, "3.0 GB"),
        ] {
            assert_eq!(size(bytes), text);
        }
    }

    #[test]
    fn progress_of_a_file_that_grew() {
        assert_eq!(Progress { done: 5, total: 0 }.fraction(), 1.0);
        assert_eq!(Progress { done: 5, total: 10 }.fraction(), 0.5);
    }
}
