#![forbid(unsafe_code)]

use std::time::Duration;

use egui::{Align2, RichText, vec2};

use super::state::{CloudState, ToastKind};
use super::util::{ACCENT, DANGER, SUCCESS};

const TOAST_TTL: Duration = Duration::from_secs(5);
/// Errors stay long enough to be read, then go: an old one next to later work only confuses.
const ERROR_TTL: Duration = Duration::from_secs(20);

/// Bottom-right toast stack. Info/success toasts auto-dismiss; errors stay until clicked.
pub fn draw_toasts(ctx: &egui::Context, cloud: &mut CloudState) {
    cloud.toasts.retain(|t| t.link.is_some() || t.created.elapsed() < if t.kind == ToastKind::Error { ERROR_TTL } else { TOAST_TTL });
    if cloud.toasts.is_empty() {
        return;
    }
    if cloud.toasts.iter().any(|t| t.link.is_none()) {
        ctx.request_repaint_after(Duration::from_millis(500));
    }

    let mut dismiss: Option<u64> = None;
    egui::Area::new(egui::Id::new("cloud_toasts"))
        .anchor(Align2::RIGHT_BOTTOM, vec2(-16.0, -44.0))
        .order(egui::Order::Tooltip)
        .show(ctx, |ui| {
            ui.set_max_width(360.0);
            for t in &cloud.toasts {
                let (accent, title) = match t.kind {
                    ToastKind::Info => (ACCENT, "Info"),
                    ToastKind::Success => (SUCCESS, "Done"),
                    ToastKind::Error => (DANGER, "Error"),
                };
                let frame = egui::Frame::popup(ui.style())
                    .fill(ui.visuals().window_fill)
                    .stroke(egui::Stroke::new(1.0_f32, accent))
                    .corner_radius(6.0)
                    .inner_margin(egui::Margin::symmetric(10, 8));
                let inner = ui
                    .push_id(t.id, |ui| {
                        frame.show(ui, |ui| {
                            ui.set_min_width(240.0);
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(title).strong().color(accent));
                                if t.repeat > 1 {
                                    ui.label(RichText::new(format!("x{}", t.repeat)).weak());
                                }
                                if t.kind == ToastKind::Error || t.link.is_some() {
                                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                        ui.label(RichText::new("click to dismiss").weak().size(10.0));
                                    });
                                }
                            });
                            ui.add(egui::Label::new(RichText::new(&t.text).color(ui.visuals().text_color())).wrap());
                            if let Some(url) = &t.link {
                                ui.hyperlink_to("Download", url);
                            }
                        })
                    })
                    .inner;
                if inner.response.interact(egui::Sense::click()).clicked() {
                    dismiss = Some(t.id);
                }
                ui.add_space(6.0);
            }
        });
    if let Some(id) = dismiss {
        cloud.toasts.retain(|t| t.id != id);
    }
}
