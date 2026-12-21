//! Native panels for Open Loops & DLQ, Control Plane, DLP & Meetings, and Settings.

use crate::theme::Palette;
use crate::types::{DesktopConfig, ThemePreset};
use egui::{CornerRadius, RichText, Stroke, Ui};

pub enum PanelAction {
    RefreshPanels,
    SetLoopStatus { id: String, status: String },
    RetryDlq(String),
    RunDlp(String),
    RunMeeting { transcript: String, persist: bool },
    SaveAndReconnect,
    ThemeChanged(ThemePreset),
}

pub fn render_loops_dlq(
    ui: &mut Ui,
    p: &Palette,
    loops: &serde_json::Value,
    dlq: &serde_json::Value,
) -> Vec<PanelAction> {
    let mut actions = Vec::new();
    ui.horizontal(|ui| {
        ui.label(
            RichText::new("Open Loops & Dead-Letter Queue")
                .strong()
                .size(18.0),
        );
        if ui.button("Refresh").clicked() {
            actions.push(PanelAction::RefreshPanels);
        }
    });
    ui.separator();

    egui::ScrollArea::vertical().show(ui, |ui| {
        let loop_items = loops
            .get("loops")
            .and_then(|x| x.as_array())
            .cloned()
            .or_else(|| loops.as_array().cloned())
            .unwrap_or_default();
        ui.label(
            RichText::new(format!("Open Loops ({})", loop_items.len()))
                .strong()
                .size(14.0)
                .color(p.accent),
        );
        if loop_items.is_empty() {
            card(ui, p, |ui| {
                ui.label(RichText::new("No open loops right now.").color(p.muted));
            });
        } else {
            for item in loop_items {
                let id = item
                    .get("id")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_owned();
                let title = item
                    .get("title")
                    .and_then(|x| x.as_str())
                    .unwrap_or("Untitled");
                let status = item
                    .get("status")
                    .and_then(|x| x.as_str())
                    .unwrap_or("open");
                let summary = item.get("summary").and_then(|x| x.as_str()).unwrap_or("");
                card(ui, p, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(title).strong().color(p.fg));
                        badge(ui, status, p.accent, p.on_accent);
                    });
                    if !summary.is_empty() {
                        ui.label(RichText::new(summary).size(12.0).color(p.muted));
                    }
                    ui.horizontal(|ui| {
                        if ui.small_button("Resolve").clicked() {
                            actions.push(PanelAction::SetLoopStatus {
                                id: id.clone(),
                                status: "resolved".to_owned(),
                            });
                        }
                        if ui.small_button("Snooze").clicked() {
                            actions.push(PanelAction::SetLoopStatus {
                                id: id.clone(),
                                status: "waiting".to_owned(),
                            });
                        }
                    });
                });
            }
        }

        ui.add_space(12.0);
        let dlq_items = dlq
            .get("entries")
            .and_then(|x| x.as_array())
            .cloned()
            .or_else(|| dlq.as_array().cloned())
            .unwrap_or_default();
        ui.label(
            RichText::new(format!("Dead-Letter Queue ({})", dlq_items.len()))
                .strong()
                .size(14.0)
                .color(p.warn),
        );
        if dlq_items.is_empty() {
            card(ui, p, |ui| {
                ui.label(RichText::new("Queue is clean — 0 dead-letter entries.").color(p.muted));
            });
        } else {
            for entry in dlq_items {
                let key = entry
                    .get("idempotency_key")
                    .or_else(|| entry.get("key"))
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_owned();
                let err = entry
                    .get("last_error")
                    .and_then(|x| x.as_str())
                    .unwrap_or("");
                card(ui, p, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(&key).monospace().strong());
                        if !key.is_empty() && ui.small_button("Retry").clicked() {
                            actions.push(PanelAction::RetryDlq(key));
                        }
                    });
                    if !err.is_empty() {
                        ui.label(RichText::new(err).size(12.0).color(p.err));
                    }
                });
            }
        }
    });
    actions
}

pub fn render_control_plane(
    ui: &mut Ui,
    p: &Palette,
    cp: &serde_json::Value,
    audit: &serde_json::Value,
) -> Vec<PanelAction> {
    let mut actions = Vec::new();
    ui.horizontal(|ui| {
        ui.label(RichText::new("Control Plane").strong().size(18.0));
        if ui.button("Refresh").clicked() {
            actions.push(PanelAction::RefreshPanels);
        }
    });
    ui.separator();

    egui::ScrollArea::vertical().show(ui, |ui| {
        ui.horizontal_wrapped(|ui| {
            metric_card(
                ui,
                p,
                "Model",
                cp.get("model").and_then(|x| x.as_str()).unwrap_or("—"),
            );
            metric_card(
                ui,
                p,
                "Perception Mode",
                cp.get("perception_mode")
                    .and_then(|x| x.as_str())
                    .unwrap_or("—"),
            );
            metric_card(
                ui,
                p,
                "Watchdog",
                cp.pointer("/watchdog/overall")
                    .and_then(|x| x.as_str())
                    .unwrap_or("—"),
            );
            let verified = audit
                .get("verified")
                .and_then(|x| x.as_bool())
                .unwrap_or(false);
            metric_card(
                ui,
                p,
                "Audit Chain",
                if verified { "Snapshot OK" } else { "Check" },
            );
        });

        ui.add_space(10.0);
        ui.label(RichText::new("Health Checks").strong().color(p.accent));
        let checks = cp
            .pointer("/watchdog/checks")
            .and_then(|x| x.as_array())
            .cloned()
            .unwrap_or_default();
        if checks.is_empty() {
            card(ui, p, |ui| {
                ui.label(RichText::new("Connect to inspect live watchdog checks.").color(p.muted));
            });
        } else {
            for chk in checks {
                let name = chk.get("name").and_then(|x| x.as_str()).unwrap_or("check");
                let status = chk.get("status").and_then(|x| x.as_str()).unwrap_or("ok");
                let detail = chk.get("detail").and_then(|x| x.as_str()).unwrap_or("");
                let col = match status {
                    "ok" | "healthy" => p.ok,
                    "warn" | "degraded" => p.warn,
                    _ => p.err,
                };
                card(ui, p, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(name).strong());
                        badge(ui, status, col, p.on_accent);
                    });
                    if !detail.is_empty() {
                        ui.label(RichText::new(detail).size(12.0).color(p.muted));
                    }
                });
            }
        }

        ui.add_space(10.0);
        ui.label(
            RichText::new("Meta-Supervisor Bottlenecks")
                .strong()
                .color(p.warn),
        );
        let bns = cp
            .get("bottlenecks")
            .and_then(|x| x.as_array())
            .cloned()
            .unwrap_or_default();
        if bns.is_empty() {
            card(ui, p, |ui| {
                ui.label(RichText::new("No active bottlenecks detected.").color(p.muted));
            });
        } else {
            for b in bns {
                let cat = b
                    .get("category")
                    .and_then(|x| x.as_str())
                    .unwrap_or("finding");
                let ev = b.get("evidence").and_then(|x| x.as_str()).unwrap_or("");
                let rec = b
                    .get("recommendation")
                    .and_then(|x| x.as_str())
                    .unwrap_or("");
                card(ui, p, |ui| {
                    ui.label(RichText::new(cat).strong().color(p.warn));
                    ui.label(RichText::new(ev).size(12.0));
                    ui.label(RichText::new(rec).size(11.5).color(p.muted));
                });
            }
        }
    });
    actions
}

#[allow(clippy::too_many_arguments)]
pub fn render_safety_meetings(
    ui: &mut Ui,
    p: &Palette,
    dlp_input: &mut String,
    dlp_result: &serde_json::Value,
    meeting_input: &mut String,
    meeting_persist: &mut bool,
    meeting_result: &serde_json::Value,
) -> Vec<PanelAction> {
    let mut actions = Vec::new();
    ui.label(
        RichText::new("DLP Firewall & Meeting Notes")
            .strong()
            .size(18.0),
    );
    ui.separator();

    egui::ScrollArea::vertical().show(ui, |ui| {
        card(ui, p, |ui| {
            ui.label(
                RichText::new("DLP & Prompt-Injection Scanner")
                    .strong()
                    .color(p.accent),
            );
            ui.add_sized(
                egui::vec2(ui.available_width(), 72.0),
                egui::TextEdit::multiline(dlp_input)
                    .hint_text("Paste untrusted email, webpage, or prompt text…"),
            );
            if ui.button("Scan Text").clicked() {
                actions.push(PanelAction::RunDlp(dlp_input.clone()));
            }
            if !dlp_result.is_null() {
                let blocked = dlp_result
                    .get("blocked")
                    .and_then(|x| x.as_bool())
                    .unwrap_or(false);
                badge(
                    ui,
                    if blocked { "BLOCKED" } else { "CLEAN" },
                    if blocked { p.err } else { p.ok },
                    p.on_accent,
                );
                if let Some(findings) = dlp_result.get("findings").and_then(|x| x.as_array()) {
                    for f in findings {
                        ui.label(
                            RichText::new(format!(
                                "• {} — {}",
                                f.get("rule").and_then(|x| x.as_str()).unwrap_or("rule"),
                                f.get("detail").and_then(|x| x.as_str()).unwrap_or("")
                            ))
                            .size(12.0)
                            .color(p.muted),
                        );
                    }
                }
            }
        });

        ui.add_space(10.0);
        card(ui, p, |ui| {
            ui.label(
                RichText::new("Meeting Transcript → Open Loops")
                    .strong()
                    .color(p.accent),
            );
            ui.add_sized(
                egui::vec2(ui.available_width(), 92.0),
                egui::TextEdit::multiline(meeting_input)
                    .hint_text("[00:10] Alice: ACTION: Send updated quote"),
            );
            ui.horizontal(|ui| {
                ui.checkbox(meeting_persist, "Save extracted actions as Open Loops");
                if ui.button("Extract").clicked() {
                    actions.push(PanelAction::RunMeeting {
                        transcript: meeting_input.clone(),
                        persist: *meeting_persist,
                    });
                }
            });
            if let Some(items) = meeting_result
                .get("action_items")
                .and_then(|x| x.as_array())
            {
                for a in items {
                    ui.label(
                        RichText::new(format!(
                            "• {}: {}",
                            a.get("speaker").and_then(|x| x.as_str()).unwrap_or("?"),
                            a.get("text").and_then(|x| x.as_str()).unwrap_or("")
                        ))
                        .size(12.0),
                    );
                }
            }
        });
    });
    actions
}

pub fn render_settings(
    ui: &mut Ui,
    p: &Palette,
    cfg: &mut DesktopConfig,
    providers: &[serde_json::Value],
    mcp: &[serde_json::Value],
) -> Vec<PanelAction> {
    let mut actions = Vec::new();
    ui.label(
        RichText::new("Settings & Server Connection")
            .strong()
            .size(18.0),
    );
    ui.separator();

    egui::ScrollArea::vertical().show(ui, |ui| {
        card(ui, p, |ui| {
            ui.label(RichText::new("Backend Server").strong().color(p.accent));
            ui.label(RichText::new("Server URL").size(12.0).color(p.muted));
            ui.add(
                egui::TextEdit::singleline(&mut cfg.server_url)
                    .hint_text("http://127.0.0.1:8765")
                    .desired_width(420.0),
            );
            ui.label(
                RichText::new("Bearer Token (optional on loopback)")
                    .size(12.0)
                    .color(p.muted),
            );
            ui.add(
                egui::TextEdit::singleline(&mut cfg.bearer_token)
                    .password(true)
                    .desired_width(420.0),
            );
            ui.label(
                RichText::new("Browser Session ID")
                    .size(12.0)
                    .color(p.muted),
            );
            ui.add(egui::TextEdit::singleline(&mut cfg.browser_id).desired_width(240.0));
            if ui.button("Save & Reconnect").clicked() {
                actions.push(PanelAction::SaveAndReconnect);
            }
        });

        ui.add_space(10.0);
        card(ui, p, |ui| {
            ui.label(RichText::new("Appearance").strong().color(p.accent));
            ui.horizontal(|ui| {
                for preset in ThemePreset::ALL {
                    let sel = cfg.theme == preset;
                    let btn = egui::Button::new(RichText::new(preset.label()).color(if sel {
                        p.on_accent
                    } else {
                        p.fg
                    }))
                    .fill(if sel { p.accent } else { p.card_alt });
                    if ui.add(btn).clicked() {
                        cfg.theme = preset;
                        actions.push(PanelAction::ThemeChanged(preset));
                    }
                }
            });
        });

        ui.add_space(10.0);
        card(ui, p, |ui| {
            ui.label(
                RichText::new(format!("Configured Providers ({})", providers.len()))
                    .strong()
                    .color(p.accent),
            );
            for prov in providers {
                let id = prov.get("id").and_then(|x| x.as_str()).unwrap_or("?");
                let status = prov.get("status").and_then(|x| x.as_str()).unwrap_or("ok");
                ui.horizontal(|ui| {
                    ui.label(RichText::new(id).monospace().strong());
                    badge(ui, status, p.ok, p.on_accent);
                });
            }
        });

        ui.add_space(10.0);
        card(ui, p, |ui| {
            ui.label(
                RichText::new(format!("MCP Servers ({})", mcp.len()))
                    .strong()
                    .color(p.accent),
            );
            for s in mcp {
                let name = s.get("name").and_then(|x| x.as_str()).unwrap_or("?");
                let status = s
                    .get("status")
                    .and_then(|x| x.as_str())
                    .unwrap_or("unknown");
                let col = match status {
                    "configured" | "connected" => p.ok,
                    "unsupported" => p.warn,
                    _ => p.muted,
                };
                ui.horizontal(|ui| {
                    ui.label(RichText::new(name).monospace().strong());
                    badge(ui, status, col, p.on_accent);
                });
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
    ui.add_space(6.0);
}

fn metric_card(ui: &mut Ui, p: &Palette, label: &str, value: &str) {
    egui::Frame::NONE
        .fill(p.card)
        .stroke(Stroke::new(1.0_f32, p.border))
        .corner_radius(CornerRadius::same(12))
        .inner_margin(egui::Margin::symmetric(16, 12))
        .show(ui, |ui| {
            ui.set_min_width(150.0);
            ui.label(RichText::new(label).size(11.5).color(p.muted));
            ui.label(RichText::new(value).strong().size(15.0).color(p.fg));
        });
}

fn badge(ui: &mut Ui, text: &str, bg: egui::Color32, fg: egui::Color32) {
    egui::Frame::NONE
        .fill(bg)
        .corner_radius(CornerRadius::same(6))
        .inner_margin(egui::Margin::symmetric(7, 2))
        .show(ui, |ui| {
            ui.label(RichText::new(text).size(10.5).strong().color(fg));
        });
}
