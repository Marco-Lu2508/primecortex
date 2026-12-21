//! Full native Workspace panel closing parity with the web UI:
//! Skills, Tools catalog, Contacts (create/delete), Task Queue, and Realtime Voice.

use crate::theme::Palette;
use crate::voice_ws::VoiceBackend;
use egui::{CornerRadius, RichText, Stroke, Ui};

pub enum WorkspaceAction {
    Refresh,
    AddContact { name: String, address: String },
    DeleteContact(String),
    EnqueueTask { title: String, description: String },
    CompleteTask(String),
    VoiceConnect(VoiceBackend),
    VoiceDisconnect,
    VoiceBargeIn,
    VoiceSendText(String),
}

#[allow(clippy::too_many_arguments)]
pub fn render_workspace(
    ui: &mut Ui,
    p: &Palette,
    skills: &[serde_json::Value],
    tools: &[String],
    contacts: &[serde_json::Value],
    tasks: &[serde_json::Value],
    contact_name: &mut String,
    contact_addr: &mut String,
    task_title: &mut String,
    task_desc: &mut String,
) -> Vec<WorkspaceAction> {
    let mut actions = Vec::new();
    ui.horizontal(|ui| {
        ui.label(
            RichText::new("Workspace: Skills, Tools, Contacts & Tasks")
                .strong()
                .size(18.0),
        );
        if ui.button("Refresh").clicked() {
            actions.push(WorkspaceAction::Refresh);
        }
    });
    ui.separator();

    egui::ScrollArea::vertical().show(ui, |ui| {
        // Skills
        card(ui, p, |ui| {
            ui.label(
                RichText::new(format!("Skills ({})", skills.len()))
                    .strong()
                    .color(p.accent),
            );
            if skills.is_empty() {
                ui.label(RichText::new("No skills loaded.").size(12.0).color(p.muted));
            } else {
                ui.horizontal_wrapped(|ui| {
                    for s in skills {
                        let name = s.get("name").and_then(|x| x.as_str()).unwrap_or("?");
                        chip(ui, p, name);
                    }
                });
            }
        });

        // Tools
        card(ui, p, |ui| {
            ui.label(
                RichText::new(format!("Registered Tools ({})", tools.len()))
                    .strong()
                    .color(p.accent),
            );
            ui.horizontal_wrapped(|ui| {
                for t in tools.iter().take(60) {
                    chip(ui, p, t);
                }
            });
            if tools.len() > 60 {
                ui.label(
                    RichText::new(format!("… and {} more", tools.len() - 60))
                        .size(11.0)
                        .color(p.muted),
                );
            }
        });

        // Contacts
        card(ui, p, |ui| {
            ui.label(
                RichText::new(format!("Contacts ({})", contacts.len()))
                    .strong()
                    .color(p.accent),
            );
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(contact_name)
                        .hint_text("Name")
                        .desired_width(160.0),
                );
                ui.add(
                    egui::TextEdit::singleline(contact_addr)
                        .hint_text("email / +49...")
                        .desired_width(220.0),
                );
                if ui.button("Add").clicked()
                    && !contact_name.trim().is_empty()
                    && !contact_addr.trim().is_empty()
                {
                    actions.push(WorkspaceAction::AddContact {
                        name: contact_name.trim().to_owned(),
                        address: contact_addr.trim().to_owned(),
                    });
                    contact_name.clear();
                    contact_addr.clear();
                }
            });
            for c in contacts {
                let id = c
                    .get("id")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_owned();
                let name = c.get("name").and_then(|x| x.as_str()).unwrap_or("?");
                let addr = c.get("address").and_then(|x| x.as_str()).unwrap_or("");
                ui.horizontal(|ui| {
                    ui.label(RichText::new(name).strong());
                    ui.label(RichText::new(addr).monospace().size(12.0).color(p.muted));
                    if !id.is_empty() && ui.small_button("Delete").clicked() {
                        actions.push(WorkspaceAction::DeleteContact(id));
                    }
                });
            }
        });

        // Tasks
        card(ui, p, |ui| {
            ui.label(
                RichText::new(format!("Task Queue ({})", tasks.len()))
                    .strong()
                    .color(p.accent),
            );
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(task_title)
                        .hint_text("Task title")
                        .desired_width(180.0),
                );
                ui.add(
                    egui::TextEdit::singleline(task_desc)
                        .hint_text("Description")
                        .desired_width(240.0),
                );
                if ui.button("Enqueue").clicked() && !task_title.trim().is_empty() {
                    actions.push(WorkspaceAction::EnqueueTask {
                        title: task_title.trim().to_owned(),
                        description: task_desc.trim().to_owned(),
                    });
                    task_title.clear();
                    task_desc.clear();
                }
            });
            for t in tasks {
                let id = t
                    .get("id")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_owned();
                let title = t.get("title").and_then(|x| x.as_str()).unwrap_or("?");
                let status = t
                    .get("status")
                    .and_then(|x| x.as_str())
                    .unwrap_or("pending");
                ui.horizontal(|ui| {
                    ui.label(RichText::new(title).strong());
                    chip(ui, p, status);
                    if status != "completed" && !id.is_empty() && ui.small_button("Done").clicked()
                    {
                        actions.push(WorkspaceAction::CompleteTask(id));
                    }
                });
            }
        });
    });
    actions
}

#[allow(clippy::too_many_arguments)]
pub fn render_voice(
    ui: &mut Ui,
    p: &Palette,
    backend: &mut VoiceBackend,
    connected: bool,
    status: &str,
    transcript: &[(String, String)],
    voice_input: &mut String,
) -> Vec<WorkspaceAction> {
    let mut actions = Vec::new();
    ui.label(
        RichText::new("Realtime Voice (Skydive / Live)")
            .strong()
            .size(18.0),
    );
    ui.separator();

    card(ui, p, |ui| {
        ui.horizontal(|ui| {
            for b in [VoiceBackend::OpenAiRealtime, VoiceBackend::GeminiLive] {
                let sel = *backend == b;
                let btn = egui::Button::new(RichText::new(b.label()).color(if sel {
                    p.on_accent
                } else {
                    p.fg
                }))
                .fill(if sel { p.accent } else { p.card_alt });
                if ui.add(btn).clicked() {
                    *backend = b;
                }
            }
            if connected {
                if ui
                    .button(RichText::new("Interrupt (Barge-In)").color(p.warn))
                    .clicked()
                {
                    actions.push(WorkspaceAction::VoiceBargeIn);
                }
                if ui
                    .button(RichText::new("Disconnect").color(p.err))
                    .clicked()
                {
                    actions.push(WorkspaceAction::VoiceDisconnect);
                }
            } else {
                let go =
                    egui::Button::new(RichText::new("Connect Live").strong().color(p.on_accent))
                        .fill(p.accent);
                if ui.add(go).clicked() {
                    actions.push(WorkspaceAction::VoiceConnect(*backend));
                }
            }
        });
        ui.label(
            RichText::new(format!("Status: {status}"))
                .size(12.0)
                .color(if connected { p.ok } else { p.muted }),
        );
    });

    card(ui, p, |ui| {
        ui.label(RichText::new("Live Transcript").strong().color(p.accent));
        egui::ScrollArea::vertical()
            .max_height(320.0)
            .stick_to_bottom(true)
            .show(ui, |ui| {
                if transcript.is_empty() {
                    ui.label(
                        RichText::new("Connect to start a realtime session.")
                            .size(12.0)
                            .color(p.muted),
                    );
                }
                for (role, text) in transcript {
                    ui.label(
                        RichText::new(format!("{role}: {text}"))
                            .size(13.0)
                            .color(p.fg),
                    );
                }
            });
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(voice_input)
                    .hint_text("Send live message…")
                    .desired_width((ui.available_width() - 90.0).max(140.0)),
            );
            if ui.button("Send").clicked() && !voice_input.trim().is_empty() {
                actions.push(WorkspaceAction::VoiceSendText(
                    voice_input.trim().to_owned(),
                ));
                voice_input.clear();
            }
        });
    });

    actions
}

fn card(ui: &mut Ui, p: &Palette, body: impl FnOnce(&mut Ui)) {
    egui::Frame::NONE
        .fill(p.card)
        .stroke(Stroke::new(1.0_f32, p.border))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(egui::Margin::symmetric(14, 12))
        .show(ui, |ui| {
            ui.set_min_width(ui.available_width().min(200.0));
            body(ui);
        });
    ui.add_space(8.0);
}

fn chip(ui: &mut Ui, p: &Palette, text: &str) {
    egui::Frame::NONE
        .fill(p.card_alt)
        .stroke(Stroke::new(1.0_f32, p.border))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(egui::Margin::symmetric(7, 3))
        .show(ui, |ui| {
            ui.label(RichText::new(text).monospace().size(11.0).color(p.fg));
        });
}
