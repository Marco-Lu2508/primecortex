//! Left navigation sidebar styled like a native ChatGPT/Claude desktop app.

use crate::theme::Palette;
use crate::types::{ActiveView, SessionSummary};
use egui::{CornerRadius, RichText, Stroke, Ui};

pub enum SidebarAction {
    NewChat,
    SelectSession(String),
    DeleteSession(String),
    SwitchView(ActiveView),
    Reconnect,
}

#[allow(clippy::too_many_arguments)]
pub fn render_sidebar(
    ui: &mut Ui,
    p: &Palette,
    active_view: ActiveView,
    active_session: Option<&str>,
    sessions: &[SessionSummary],
    search: &mut String,
    connected: bool,
    provider: &str,
    model: &str,
) -> Option<SidebarAction> {
    let mut action = None;

    ui.add_space(6.0);
    // Brand header
    ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(egui::vec2(28.0, 28.0), egui::Sense::hover());
        ui.painter()
            .rect_filled(rect, CornerRadius::same(8), p.accent);
        ui.painter().text(
            rect.center(),
            egui::Align2::CENTER_CENTER,
            "P",
            egui::FontId::proportional(16.0),
            p.on_accent,
        );
        ui.vertical(|ui| {
            ui.label(RichText::new("PrimeCortex").strong().size(15.5).color(p.fg));
            ui.label(RichText::new("Native Desktop").size(10.5).color(p.muted));
        });
    });

    ui.add_space(8.0);
    let new_btn = egui::Button::new(
        RichText::new("+  New Chat")
            .strong()
            .color(p.on_accent)
            .size(13.5),
    )
    .fill(p.accent)
    .corner_radius(CornerRadius::same(10))
    .min_size(egui::vec2(ui.available_width(), 34.0));
    if ui.add(new_btn).clicked() {
        action = Some(SidebarAction::NewChat);
    }

    ui.add_space(10.0);
    let nav_items = [
        (ActiveView::Chat, "Chat"),
        (ActiveView::Browser, "Live Chrome"),
        (ActiveView::Voice, "Realtime Voice"),
        (ActiveView::Workspace, "Workspace"),
        (ActiveView::LoopsAndDlq, "Open Loops & DLQ"),
        (ActiveView::ControlPlane, "Control Plane"),
        (ActiveView::SafetyAndMeetings, "DLP & Meetings"),
        (ActiveView::Settings, "Settings"),
    ];
    for (view, label) in nav_items {
        let selected = active_view == view;
        let btn = egui::Button::new(
            RichText::new(label)
                .color(if selected { p.fg } else { p.muted })
                .strong()
                .size(13.0),
        )
        .fill(if selected {
            p.card_alt
        } else {
            egui::Color32::TRANSPARENT
        })
        .stroke(if selected {
            Stroke::new(1.0_f32, p.border)
        } else {
            Stroke::NONE
        })
        .corner_radius(CornerRadius::same(8))
        .min_size(egui::vec2(ui.available_width(), 30.0));
        if ui.add(btn).clicked() {
            action = Some(SidebarAction::SwitchView(view));
        }
    }

    ui.add_space(10.0);
    ui.separator();
    ui.add_space(4.0);
    ui.add(
        egui::TextEdit::singleline(search)
            .hint_text("Search chats…")
            .desired_width(f32::INFINITY),
    );
    ui.add_space(6.0);

    let filter = search.trim().to_lowercase();
    let footer_h = 56.0;
    let list_h = (ui.available_height() - footer_h).max(60.0);
    egui::ScrollArea::vertical()
        .id_salt("sessions_scroll")
        .max_height(list_h)
        .auto_shrink([false, false])
        .show(ui, |ui| {
            let mut shown = 0;
            for s in sessions {
                if !filter.is_empty() && !s.title.to_lowercase().contains(&filter) {
                    continue;
                }
                shown += 1;
                let selected = active_session == Some(s.id.as_str());
                ui.horizontal(|ui| {
                    let row_w = (ui.available_width() - 28.0).max(80.0);
                    let title = if s.title.chars().count() > 26 {
                        let cut: String = s.title.chars().take(25).collect();
                        format!("{cut}…")
                    } else {
                        s.title.clone()
                    };
                    let btn = egui::Button::new(
                        RichText::new(title)
                            .color(if selected { p.fg } else { p.muted })
                            .size(12.5),
                    )
                    .fill(if selected {
                        p.card
                    } else {
                        egui::Color32::TRANSPARENT
                    })
                    .stroke(Stroke::NONE)
                    .corner_radius(CornerRadius::same(7))
                    .min_size(egui::vec2(row_w, 28.0));
                    if ui.add(btn).clicked() {
                        action = Some(SidebarAction::SelectSession(s.id.clone()));
                    }
                    if ui
                        .small_button(RichText::new("×").color(p.muted))
                        .on_hover_text("Delete chat")
                        .clicked()
                    {
                        action = Some(SidebarAction::DeleteSession(s.id.clone()));
                    }
                });
            }
            if shown == 0 {
                ui.add_space(10.0);
                ui.label(
                    RichText::new(if sessions.is_empty() {
                        "No chats yet."
                    } else {
                        "No matches."
                    })
                    .size(12.0)
                    .color(p.muted),
                );
            }
        });

    ui.separator();
    ui.horizontal(|ui| {
        let dot_color = if connected { p.ok } else { p.err };
        let (rect, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
        ui.painter().circle_filled(rect.center(), 4.5, dot_color);
        ui.vertical(|ui| {
            let status_txt = if connected {
                if model.is_empty() { "Connected" } else { model }
            } else {
                "Disconnected"
            };
            ui.label(RichText::new(status_txt).size(11.5).strong().color(p.fg));
            if connected && !provider.is_empty() {
                ui.label(RichText::new(provider).size(10.5).color(p.muted));
            }
        });
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if ui.small_button("↻").on_hover_text("Reconnect").clicked() {
                action = Some(SidebarAction::Reconnect);
            }
        });
    });

    action
}
