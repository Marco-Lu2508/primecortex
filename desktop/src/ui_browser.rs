//! Interactive Live Chrome viewport rendered directly onto a native GPU texture.
//! Supports real mouse click/move/scroll, keyboard input, Back/Forward/Reload,
//! URL navigation, and split-pane docking alongside the chat.

use crate::theme::Palette;
use crate::types::{BrowserCommand, BrowserMeta};
use egui::{CornerRadius, Key, RichText, Stroke, TextureHandle, Ui};

pub enum BrowserUiAction {
    StartAndConnect(String),
    Reconnect,
    Command(BrowserCommand),
}

#[allow(clippy::too_many_arguments)]
pub fn render_browser_panel(
    ui: &mut Ui,
    p: &Palette,
    texture: Option<&TextureHandle>,
    meta: &BrowserMeta,
    url_bar: &mut String,
    connected: bool,
    running: bool,
    status_msg: &str,
    last_err: Option<&str>,
) -> Vec<BrowserUiAction> {
    let mut actions = Vec::new();

    // Top browser chrome toolbar
    egui::Frame::NONE
        .fill(p.card)
        .stroke(Stroke::new(1.0_f32, p.border))
        .corner_radius(CornerRadius::same(10))
        .inner_margin(egui::Margin::symmetric(8, 6))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                if ui.small_button("←").on_hover_text("Back").clicked() {
                    actions.push(BrowserUiAction::Command(BrowserCommand::Action(
                        "back".to_owned(),
                    )));
                }
                if ui.small_button("→").on_hover_text("Forward").clicked() {
                    actions.push(BrowserUiAction::Command(BrowserCommand::Action(
                        "forward".to_owned(),
                    )));
                }
                if ui.small_button("↻").on_hover_text("Reload").clicked() {
                    actions.push(BrowserUiAction::Command(BrowserCommand::Action(
                        "reload".to_owned(),
                    )));
                }
                let edit = ui.add(
                    egui::TextEdit::singleline(url_bar)
                        .hint_text("https://example.com")
                        .desired_width((ui.available_width() - 125.0).max(100.0)),
                );
                let enter_hit = edit.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
                if enter_hit || ui.button("Go").clicked() {
                    let target = normalize_url(url_bar.trim());
                    *url_bar = target.clone();
                    if connected {
                        actions.push(BrowserUiAction::Command(BrowserCommand::Navigate(target)));
                    } else {
                        actions.push(BrowserUiAction::StartAndConnect(target));
                    }
                }
                let start_label = if running && connected {
                    "Live"
                } else if running {
                    "Attach"
                } else {
                    "Start"
                };
                let btn =
                    egui::Button::new(RichText::new(start_label).strong().color(if connected {
                        p.ok
                    } else {
                        p.on_accent
                    }))
                    .fill(if connected { p.card_alt } else { p.accent });
                if ui.add(btn).clicked() {
                    if running {
                        actions.push(BrowserUiAction::Reconnect);
                    } else {
                        actions.push(BrowserUiAction::StartAndConnect(normalize_url(
                            url_bar.trim(),
                        )));
                    }
                }
            });
        });

    if let Some(err) = last_err {
        ui.label(RichText::new(err).size(11.5).color(p.err));
    }

    ui.add_space(6.0);
    let avail = ui.available_size();
    let frame_rect = egui::Frame::NONE
        .fill(egui::Color32::from_rgb(0x09, 0x0a, 0x0d))
        .stroke(Stroke::new(1.0_f32, p.border))
        .corner_radius(CornerRadius::same(10))
        .show(ui, |ui| {
            if let Some(tex) = texture {
                let tex_size = tex.size_vec2();
                let vw = (meta.width.max(1) as f32).max(tex_size.x);
                let vh = (meta.height.max(1) as f32).max(tex_size.y);
                let aspect = vw / vh;
                let max_w = (avail.x - 4.0).max(100.0);
                let max_h = (avail.y - 26.0).max(120.0);
                let (draw_w, draw_h) = if max_w / max_h > aspect {
                    (max_h * aspect, max_h)
                } else {
                    (max_w, max_w / aspect)
                };
                let (rect, resp) = ui
                    .allocate_exact_size(egui::vec2(draw_w, draw_h), egui::Sense::click_and_drag());
                ui.painter().image(
                    tex.id(),
                    rect,
                    egui::Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                    egui::Color32::WHITE,
                );
                if resp.clicked() {
                    resp.request_focus();
                }

                // Map native widget pointer coordinates -> real Chrome viewport pixels
                let to_vp = |pos: egui::Pos2| -> (f64, f64) {
                    let nx = ((pos.x - rect.left()) / rect.width()).clamp(0.0, 1.0) as f64;
                    let ny = ((pos.y - rect.top()) / rect.height()).clamp(0.0, 1.0) as f64;
                    (
                        nx * f64::from(meta.width.max(1280)),
                        ny * f64::from(meta.height.max(800)),
                    )
                };

                if resp.hovered() {
                    ui.input(|i| {
                        let scroll = i.smooth_scroll_delta;
                        if (scroll.y.abs() > 0.5 || scroll.x.abs() > 0.5)
                            && let Some(pos) = i.pointer.hover_pos()
                        {
                            let (x, y) = to_vp(pos);
                            actions.push(BrowserUiAction::Command(BrowserCommand::Mouse {
                                kind: "mouseWheel".to_owned(),
                                x,
                                y,
                                button: "none".to_owned(),
                                buttons: 0,
                                click_count: 0,
                                delta_x: (-scroll.x) as f64,
                                delta_y: (-scroll.y) as f64,
                            }));
                        }
                    });
                }

                if let Some(pos) = resp.interact_pointer_pos() {
                    let (x, y) = to_vp(pos);
                    if resp.clicked() {
                        actions.push(BrowserUiAction::Command(BrowserCommand::Mouse {
                            kind: "mousePressed".to_owned(),
                            x,
                            y,
                            button: "left".to_owned(),
                            buttons: 1,
                            click_count: 1,
                            delta_x: 0.0,
                            delta_y: 0.0,
                        }));
                        actions.push(BrowserUiAction::Command(BrowserCommand::Mouse {
                            kind: "mouseReleased".to_owned(),
                            x,
                            y,
                            button: "left".to_owned(),
                            buttons: 0,
                            click_count: 1,
                            delta_x: 0.0,
                            delta_y: 0.0,
                        }));
                    } else if resp.secondary_clicked() {
                        actions.push(BrowserUiAction::Command(BrowserCommand::Mouse {
                            kind: "mousePressed".to_owned(),
                            x,
                            y,
                            button: "right".to_owned(),
                            buttons: 2,
                            click_count: 1,
                            delta_x: 0.0,
                            delta_y: 0.0,
                        }));
                        actions.push(BrowserUiAction::Command(BrowserCommand::Mouse {
                            kind: "mouseReleased".to_owned(),
                            x,
                            y,
                            button: "right".to_owned(),
                            buttons: 0,
                            click_count: 1,
                            delta_x: 0.0,
                            delta_y: 0.0,
                        }));
                    }
                }

                if resp.has_focus() {
                    ui.input(|i| {
                        for ev in &i.events {
                            match ev {
                                egui::Event::Text(t) => {
                                    actions.push(BrowserUiAction::Command(
                                        BrowserCommand::InsertText(t.clone()),
                                    ));
                                }
                                egui::Event::Key {
                                    key, pressed: true, ..
                                } => {
                                    if let Some(cdp_key) = map_egui_key(*key) {
                                        actions.push(BrowserUiAction::Command(
                                            BrowserCommand::Key {
                                                kind: "keyDown".to_owned(),
                                                key: cdp_key.to_owned(),
                                                text: None,
                                                modifiers: 0,
                                            },
                                        ));
                                        actions.push(BrowserUiAction::Command(
                                            BrowserCommand::Key {
                                                kind: "keyUp".to_owned(),
                                                key: cdp_key.to_owned(),
                                                text: None,
                                                modifiers: 0,
                                            },
                                        ));
                                    }
                                }
                                _ => {}
                            }
                        }
                    });
                }
            } else {
                let (rect, _) = ui.allocate_exact_size(
                    egui::vec2((avail.x - 4.0).max(160.0), (avail.y - 26.0).max(160.0)),
                    egui::Sense::hover(),
                );
                ui.painter().text(
                    rect.center() - egui::vec2(0.0, 14.0),
                    egui::Align2::CENTER_CENTER,
                    "Live Chrome Viewport",
                    egui::FontId::proportional(18.0),
                    p.fg,
                );
                ui.painter().text(
                    rect.center() + egui::vec2(0.0, 14.0),
                    egui::Align2::CENTER_CENTER,
                    status_msg,
                    egui::FontId::proportional(12.5),
                    p.muted,
                );
            }
        });
    let _ = frame_rect;
    if !meta.title.is_empty() {
        ui.label(
            RichText::new(format!("{}  ·  {}×{}", meta.title, meta.width, meta.height))
                .size(11.0)
                .color(p.muted),
        );
    }
    actions
}

fn normalize_url(raw: &str) -> String {
    if raw.is_empty() {
        "https://example.com".to_owned()
    } else if raw.starts_with("http://") || raw.starts_with("https://") {
        raw.to_owned()
    } else {
        format!("https://{raw}")
    }
}

fn map_egui_key(k: Key) -> Option<&'static str> {
    match k {
        Key::Enter => Some("Enter"),
        Key::Backspace => Some("Backspace"),
        Key::Tab => Some("Tab"),
        Key::Escape => Some("Escape"),
        Key::Delete => Some("Delete"),
        Key::ArrowLeft => Some("ArrowLeft"),
        Key::ArrowRight => Some("ArrowRight"),
        Key::ArrowUp => Some("ArrowUp"),
        Key::ArrowDown => Some("ArrowDown"),
        Key::Home => Some("Home"),
        Key::End => Some("End"),
        Key::PageUp => Some("PageUp"),
        Key::PageDown => Some("PageDown"),
        _ => None,
    }
}
