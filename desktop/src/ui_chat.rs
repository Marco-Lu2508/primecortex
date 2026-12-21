//! Native Chat view with streaming bubbles, collapsible thinking/tool cards,
//! inline approval buttons, welcome screen, and bottom composer with split-browser toggle.

use crate::theme::Palette;
use crate::types::{ChatItem, ChatRole};
use egui::{CornerRadius, Key, RichText, Stroke, Ui};

pub enum ChatAction {
    Send(String),
    Stop,
    Approve {
        approval_id: String,
        approved: bool,
        remember: bool,
    },
    ToggleSplitBrowser,
}

#[allow(clippy::too_many_arguments)]
pub fn render_chat(
    ui: &mut Ui,
    p: &Palette,
    session_title: &str,
    items: &mut [ChatItem],
    composer: &mut String,
    streaming: bool,
    split_browser: bool,
    last_usage: &str,
    model: &str,
) -> Vec<ChatAction> {
    let mut actions = Vec::new();

    // Header bar
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(if session_title.is_empty() {
                "PrimeCortex"
            } else {
                session_title
            })
            .strong()
            .size(16.0)
            .color(p.fg),
        );
        if !last_usage.is_empty() {
            ui.label(RichText::new(last_usage).size(11.0).color(p.muted));
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let toggle = egui::Button::new(
                RichText::new(if split_browser {
                    "Hide Chrome"
                } else {
                    "Live Chrome"
                })
                .size(12.0)
                .color(if split_browser { p.on_accent } else { p.fg }),
            )
            .fill(if split_browser { p.accent } else { p.card_alt });
            if ui.add(toggle).clicked() {
                actions.push(ChatAction::ToggleSplitBrowser);
            }
        });
    });
    ui.separator();

    // Message timeline
    let composer_reserve = 104.0;
    let scroll_h = (ui.available_height() - composer_reserve).max(120.0);
    egui::ScrollArea::vertical()
        .id_salt("chat_timeline")
        .max_height(scroll_h)
        .auto_shrink([false, false])
        .stick_to_bottom(true)
        .show(ui, |ui| {
            if items.is_empty() {
                ui.add_space(48.0);
                ui.vertical_centered(|ui| {
                    let (rect, _) =
                        ui.allocate_exact_size(egui::vec2(52.0, 52.0), egui::Sense::hover());
                    ui.painter()
                        .rect_filled(rect, CornerRadius::same(14), p.accent);
                    ui.painter().text(
                        rect.center(),
                        egui::Align2::CENTER_CENTER,
                        "P",
                        egui::FontId::proportional(28.0),
                        p.on_accent,
                    );
                    ui.add_space(12.0);
                    ui.label(
                        RichText::new("What should PrimeCortex work on?")
                            .strong()
                            .size(21.0)
                            .color(p.fg),
                    );
                    ui.add_space(4.0);
                    ui.label(
                        RichText::new(format!(
                            "Model: {}  ·  Native GPU UI + Live Chrome",
                            if model.is_empty() {
                                "connecting…"
                            } else {
                                model
                            }
                        ))
                        .size(12.5)
                        .color(p.muted),
                    );
                    ui.add_space(20.0);
                    ui.horizontal_wrapped(|ui| {
                        for prompt in [
                            "Open example.com in Chrome and summarize it",
                            "Check system health & open loops",
                            "Explain how PrimeCortex routes browser tasks",
                        ] {
                            let chip =
                                egui::Button::new(RichText::new(prompt).size(12.5).color(p.fg))
                                    .fill(p.card)
                                    .stroke(Stroke::new(1.0_f32, p.border))
                                    .corner_radius(CornerRadius::same(10));
                            if ui.add(chip).clicked() {
                                actions.push(ChatAction::Send(prompt.to_owned()));
                            }
                        }
                    });
                });
                return;
            }

            ui.add_space(8.0);
            for item in items.iter_mut() {
                match item.role {
                    ChatRole::User => {
                        ui.with_layout(egui::Layout::right_to_left(egui::Align::TOP), |ui| {
                            egui::Frame::NONE
                                .fill(p.card_alt)
                                .stroke(Stroke::new(1.0_f32, p.border))
                                .corner_radius(CornerRadius::same(14))
                                .inner_margin(egui::Margin::symmetric(14, 10))
                                .show(ui, |ui| {
                                    ui.set_max_width(560.0);
                                    ui.label(RichText::new(&item.text).size(13.5).color(p.fg));
                                });
                        });
                        ui.add_space(10.0);
                    }
                    ChatRole::Assistant => {
                        egui::Frame::NONE
                            .fill(p.card)
                            .stroke(Stroke::new(1.0_f32, p.border))
                            .corner_radius(CornerRadius::same(14))
                            .inner_margin(egui::Margin::symmetric(16, 12))
                            .show(ui, |ui| {
                                ui.set_min_width(ui.available_width().min(200.0));
                                if !item.thinking.is_empty() {
                                    let hdr = if item.show_thinking {
                                        "▾ Reasoning"
                                    } else {
                                        "▸ Reasoning"
                                    };
                                    if ui
                                        .small_button(RichText::new(hdr).size(11.5).color(p.muted))
                                        .clicked()
                                    {
                                        item.show_thinking = !item.show_thinking;
                                    }
                                    if item.show_thinking {
                                        egui::Frame::NONE
                                            .fill(p.input)
                                            .corner_radius(CornerRadius::same(8))
                                            .inner_margin(egui::Margin::symmetric(10, 8))
                                            .show(ui, |ui| {
                                                ui.label(
                                                    RichText::new(&item.thinking)
                                                        .size(11.5)
                                                        .color(p.muted)
                                                        .monospace(),
                                                );
                                            });
                                        ui.add_space(4.0);
                                    }
                                }
                                for tc in &item.tools {
                                    let status_color = if !tc.finished {
                                        p.warn
                                    } else if tc.is_error {
                                        p.err
                                    } else {
                                        p.ok
                                    };
                                    let status_lbl = if !tc.finished {
                                        "running"
                                    } else if tc.is_error {
                                        "error"
                                    } else {
                                        "done"
                                    };
                                    egui::Frame::NONE
                                        .fill(p.input)
                                        .stroke(Stroke::new(1.0_f32, p.border))
                                        .corner_radius(CornerRadius::same(8))
                                        .inner_margin(egui::Margin::symmetric(10, 6))
                                        .show(ui, |ui| {
                                            ui.horizontal(|ui| {
                                                ui.label(
                                                    RichText::new(format!("⚙  {}", tc.tool))
                                                        .strong()
                                                        .monospace()
                                                        .size(12.0)
                                                        .color(p.fg),
                                                );
                                                ui.label(
                                                    RichText::new(status_lbl)
                                                        .size(11.0)
                                                        .color(status_color),
                                                );
                                            });
                                            if !tc.arguments.is_empty() && tc.arguments != "{}" {
                                                ui.label(
                                                    RichText::new(truncate_str(&tc.arguments, 180))
                                                        .size(11.0)
                                                        .monospace()
                                                        .color(p.muted),
                                                );
                                            }
                                            if !tc.preview.is_empty() {
                                                ui.label(
                                                    RichText::new(truncate_str(&tc.preview, 220))
                                                        .size(11.0)
                                                        .color(p.muted),
                                                );
                                            }
                                        });
                                    ui.add_space(4.0);
                                }
                                if let Some(ap) = &mut item.approval {
                                    egui::Frame::NONE
                                        .fill(p.input)
                                        .stroke(Stroke::new(1.5_f32, p.warn))
                                        .corner_radius(CornerRadius::same(10))
                                        .inner_margin(egui::Margin::symmetric(12, 8))
                                        .show(ui, |ui| {
                                            ui.label(
                                                RichText::new(format!(
                                                    "Approval required: {}",
                                                    ap.tool
                                                ))
                                                .strong()
                                                .color(p.warn),
                                            );
                                            ui.label(
                                                RichText::new(truncate_str(&ap.arguments, 260))
                                                    .monospace()
                                                    .size(11.0)
                                                    .color(p.muted),
                                            );
                                            if ap.decided.is_none() {
                                                ui.horizontal(|ui| {
                                                    if ui
                                                        .button(RichText::new("Allow").color(p.ok))
                                                        .clicked()
                                                    {
                                                        ap.decided = Some(true);
                                                        actions.push(ChatAction::Approve {
                                                            approval_id: ap.approval_id.clone(),
                                                            approved: true,
                                                            remember: false,
                                                        });
                                                    }
                                                    if ui
                                                        .button(
                                                            RichText::new("Allow Always")
                                                                .color(p.accent),
                                                        )
                                                        .clicked()
                                                    {
                                                        ap.decided = Some(true);
                                                        actions.push(ChatAction::Approve {
                                                            approval_id: ap.approval_id.clone(),
                                                            approved: true,
                                                            remember: true,
                                                        });
                                                    }
                                                    if ui
                                                        .button(RichText::new("Deny").color(p.err))
                                                        .clicked()
                                                    {
                                                        ap.decided = Some(false);
                                                        actions.push(ChatAction::Approve {
                                                            approval_id: ap.approval_id.clone(),
                                                            approved: false,
                                                            remember: false,
                                                        });
                                                    }
                                                });
                                            } else {
                                                ui.label(
                                                    RichText::new(if ap.decided == Some(true) {
                                                        "Approved"
                                                    } else {
                                                        "Denied"
                                                    })
                                                    .size(11.5)
                                                    .color(p.muted),
                                                );
                                            }
                                        });
                                    ui.add_space(4.0);
                                }
                                if !item.text.is_empty() {
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(&item.text).size(13.5).color(p.fg),
                                        )
                                        .wrap()
                                        .selectable(true),
                                    );
                                    ui.with_layout(
                                        egui::Layout::right_to_left(egui::Align::Center),
                                        |ui| {
                                            if ui
                                                .small_button(
                                                    RichText::new("Copy").size(10.5).color(p.muted),
                                                )
                                                .clicked()
                                            {
                                                ui.ctx().copy_text(item.text.clone());
                                            }
                                        },
                                    );
                                }
                            });
                        ui.add_space(10.0);
                    }
                }
            }
            if streaming {
                ui.label(RichText::new("● Generating…").size(12.0).color(p.accent));
            }
        });

    // Bottom composer
    ui.add_space(6.0);
    egui::Frame::NONE
        .fill(p.card)
        .stroke(Stroke::new(1.0_f32, p.border))
        .corner_radius(CornerRadius::same(14))
        .inner_margin(egui::Margin::symmetric(12, 10))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                let text_w = (ui.available_width() - 92.0).max(160.0);
                let resp = ui.add_sized(
                    egui::vec2(text_w, 46.0),
                    egui::TextEdit::multiline(composer)
                        .hint_text("Message PrimeCortex…  (Enter to send, Shift+Enter newline)")
                        .frame(false),
                );
                let send_enter = resp.has_focus()
                    && ui.input(|i| i.key_pressed(Key::Enter) && !i.modifiers.shift);
                if streaming {
                    let stop_btn = egui::Button::new(RichText::new("Stop").strong().color(p.fg))
                        .fill(p.err)
                        .min_size(egui::vec2(78.0, 40.0))
                        .corner_radius(CornerRadius::same(10));
                    if ui.add(stop_btn).clicked() {
                        actions.push(ChatAction::Stop);
                    }
                } else {
                    let send_btn =
                        egui::Button::new(RichText::new("Send").strong().color(p.on_accent))
                            .fill(p.accent)
                            .min_size(egui::vec2(78.0, 40.0))
                            .corner_radius(CornerRadius::same(10));
                    if (ui.add(send_btn).clicked() || send_enter) && !composer.trim().is_empty() {
                        let msg = composer.trim().to_owned();
                        composer.clear();
                        actions.push(ChatAction::Send(msg));
                    }
                }
            });
        });

    actions
}

fn truncate_str(s: &str, max: usize) -> String {
    if s.chars().count() > max {
        let cut: String = s.chars().take(max).collect();
        format!("{cut}…")
    } else {
        s.to_owned()
    }
}
