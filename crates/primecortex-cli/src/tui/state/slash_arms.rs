//! Slash-command arms extracted from `try_slash_command` (C17 split):
//! session undo and the model/reasoning/personality settings.

use super::*;

impl TuiState {
    pub(super) fn slash_undo(&mut self) -> Vec<Effect> {
                    self.clear_composer();
                    match self.active_session {
                        None => {
                            self.lines.push(TranscriptLine::System(
                                "no active session — nothing to undo".to_owned(),
                            ));
                        }
                        Some(id) => {
                            if self.cwd.is_empty() {
                                self.lines.push(TranscriptLine::System(
                                    "no checkpoints for this session yet".to_owned(),
                                ));
                            } else {
                                let store = primecortex_core::CheckpointStore::new(&self.cwd);
                                match store.latest(&id.to_string()) {
                                    Ok(Some(manifest)) => {
                                        self.pending_undo = Some(PendingUndo {
                                            session_id: id,
                                            checkpoint_id: manifest.id.clone(),
                                        });
                                        self.undo_applied = false;
                                        self.lines.push(TranscriptLine::System(format!(
                                            "press y to restore checkpoint {} (files only — the conversation is not rolled back), any other key or /redo cancels",
                                            manifest.id
                                        )));
                                    }
                                    Ok(None) => {
                                        self.lines.push(TranscriptLine::System(
                                            "no checkpoints for this session yet".to_owned(),
                                        ));
                                    }
                                    Err(e) => {
                                        self.lines.push(TranscriptLine::System(format!(
                                            "could not read checkpoints: {e}"
                                        )));
                                    }
                                }
                            }
                        }
                    }
                    Vec::new()
    }

    pub(super) fn slash_model(&mut self, arg: &str) -> Vec<Effect> {
                    self.clear_composer();
                    if arg.is_empty() {
                        self.lines.push(TranscriptLine::System(format!(
                            "model: {} (usage: /model <name> or Ctrl-M)",
                            self.model
                        )));
                        Vec::new()
                    } else {
                        self.model = arg.to_owned();
                        self.lines.push(TranscriptLine::System(format!(
                            "model set to {arg} for subsequent turns"
                        )));
                        vec![Effect::SetModel(arg.to_owned())]
                    }
    }

    pub(super) fn slash_reasoning(&mut self, arg: &str) -> Vec<Effect> {
                    self.clear_composer();
                    let info = primecortex_provider::models_dev::resolve_model_info(
                        None,
                        "",
                        &self.model,
                    );
                    let supported = &info.reasoning_levels;
                    if arg.is_empty() {
                        let avail = if supported.is_empty() {
                            "none (model does not support reasoning)".to_owned()
                        } else {
                            supported.join("|")
                        };
                        self.lines.push(TranscriptLine::System(format!(
                            "reasoning: {} (supported for {}: {})",
                            self.reasoning_effort, self.model, avail
                        )));
                        Vec::new()
                    } else if matches!(
                        arg,
                        "low" | "medium" | "high" | "xhigh" | "max" | "none" | "off" | "on"
                    ) {
                        if !supported.is_empty()
                            && !matches!(arg, "none" | "off")
                            && !supported.iter().any(|s| s == arg)
                        {
                            self.lines.push(TranscriptLine::System(format!(
                                "reasoning {arg:?} not supported by {} (allowed: {})",
                                self.model,
                                supported.join("|")
                            )));
                            Vec::new()
                        } else {
                            let canonical = if arg == "off" { "none" } else { arg };
                            self.reasoning_effort = canonical.to_owned();
                            self.lines.push(TranscriptLine::System(format!(
                                "reasoning effort set to {canonical} for subsequent turns"
                            )));
                            vec![Effect::SetReasoning(canonical.to_owned())]
                        }
                    } else {
                        self.lines.push(TranscriptLine::System(format!(
                            "unknown reasoning effort {arg:?} (allowed: {})",
                            if supported.is_empty() {
                                "low|medium|high|max|none".to_owned()
                            } else {
                                supported.join("|")
                            }
                        )));
                        Vec::new()
                    }
    }

    pub(super) fn slash_personality(&mut self, arg: &str) -> Vec<Effect> {
                    self.clear_composer();
                    if arg.is_empty() {
                        self.lines.push(TranscriptLine::System(format!(
                            "personality: {} (usage: /personality <name>; default = built-in prompt, custom reads $PRIMECORTEX_PERSONALITY_FILE or ~/.config/primecortex/personality.md)",
                            self.personality
                        )));
                        Vec::new()
                    } else {
                        self.personality = arg.to_owned();
                        self.lines.push(TranscriptLine::System(format!(
                            "personality set to {arg} for subsequent turns"
                        )));
                        vec![Effect::SetPersonality(arg.to_owned())]
                    }
    }
}
