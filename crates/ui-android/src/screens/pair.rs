//! Companion pairing screen: the TV cannot mint a Bouygues KS itself, so it
//! shows a URL (and a QR code for it) and waits for a capable device — the
//! desktop app, or a phone browser — to POST the KS to its LAN listener. The
//! listener and KS storage live in `frenchetv_core::companion`; this screen is
//! only the waiting UI. The matrix is drawn as plain rectangles, so no image
//! decoding is involved.

use egui::{Color32, FontId, Key, Rect, RichText, Sense, Vec2};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

pub enum PairAction {
    None,
    Cancel,
}

pub struct PairScreen {
    url: String,
    qr: Option<(usize, Vec<bool>)>,
    /// Shared with the listener thread: set true to make it stop without
    /// storing a KS, so leaving this screen cannot be overtaken by a late POST.
    cancel: Arc<AtomicBool>,
}

impl PairScreen {
    pub fn new(url: String, qr: Option<(usize, Vec<bool>)>, cancel: Arc<AtomicBool>) -> Self {
        Self { url, qr, cancel }
    }

    pub fn show(&mut self, ctx: &egui::Context) -> PairAction {
        let mut action = PairAction::None;
        if ctx.input(|i| i.key_pressed(Key::Escape)) {
            self.cancel.store(true, Ordering::Relaxed);
            action = PairAction::Cancel;
        }

        egui::CentralPanel::default()
            .frame(egui::Frame::none().fill(Color32::from_rgb(13, 15, 20)))
            .show(ctx, |ui| {
                ui.vertical_centered(|ui| {
                    ui.add_space(24.0);
                    ui.label(
                        RichText::new("Appairage B.tv")
                            .font(FontId::proportional(28.0))
                            .color(Color32::WHITE),
                    );
                    ui.add_space(8.0);
                    ui.label(
                        RichText::new("Sur un PC ou un téléphone du même réseau Wi-Fi :")
                            .font(FontId::proportional(18.0))
                            .color(Color32::from_rgb(180, 180, 180)),
                    );
                    ui.label(
                        RichText::new(
                            "scanne le QR code ou ouvre l'adresse, puis envoie ton KS B.tv.",
                        )
                        .font(FontId::proportional(18.0))
                        .color(Color32::from_rgb(180, 180, 180)),
                    );
                    ui.add_space(16.0);
                    if let Some((w, cells)) = &self.qr {
                        draw_qr(ui, *w, cells, 320.0);
                    }
                    ui.add_space(12.0);
                    ui.label(
                        RichText::new(&self.url)
                            .font(FontId::monospace(22.0))
                            .color(Color32::WHITE),
                    );
                    ui.add_space(16.0);
                    ui.label(
                        RichText::new("En attente du KS…")
                            .font(FontId::proportional(18.0))
                            .color(Color32::from_rgb(150, 200, 150)),
                    );
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new("(Retour pour annuler)")
                            .font(FontId::proportional(14.0))
                            .color(Color32::from_rgb(120, 120, 120)),
                    );
                });
            });

        action
    }
}

/// Paint the QR matrix as black squares on a white field, with a quiet border
/// so scanners lock on.
fn draw_qr(ui: &mut egui::Ui, w: usize, cells: &[bool], size: f32) {
    let quiet = 2usize;
    let modules = (w + quiet * 2) as f32;
    let cell = size / modules;
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(size), Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 0.0, Color32::WHITE);
    for y in 0..w {
        for x in 0..w {
            if cells[y * w + x] {
                let min =
                    rect.min + Vec2::new((x + quiet) as f32 * cell, (y + quiet) as f32 * cell);
                painter.rect_filled(
                    Rect::from_min_size(min, Vec2::splat(cell)),
                    0.0,
                    Color32::BLACK,
                );
            }
        }
    }
}
