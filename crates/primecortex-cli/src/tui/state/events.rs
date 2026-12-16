//! Turn-event handling (`apply_event`) and the `TurnEvent` enum.

use super::*;

/// Events arriving from the agent run or async hub tasks.
#[derive(Debug, Clone)]
pub enum TurnEvent {
    TextDelta(String),
    ThinkingDelta(String),
    ToolStarted {
        name: String,
        args_summary: String,
    },
    ToolFinished {
        name: String,
        is_error: bool,
    },
    ToolOutput {
        name: String,
        output: String,
    },
    SteerApplied(String),
    WorkspaceFilesLoaded(Vec<String>),
    FilePreviewLoaded {
        path: String,
        content: String,
        git_status: String,
    },
    UsageUpdated {
        prompt_tokens: u64,
        completion_tokens: u64,
        cached_tokens: u64,
    },
    SubagentsLoaded(Vec<primecortex_core::SubagentSnapshot>),
    ApprovalRequested {
        tool: String,
        arguments_summary: String,
    },
    TurnFinished {
        summary: String,
    },
    TurnFailed {
        message: String,
    },
    SessionsLoaded(Vec<Session>),
    SessionActivated {
        session_id: SessionId,
    },
    Notice(String),
    LiveModelsFetched {
        provider_id: String,
        models: Vec<String>,
        error: Option<String>,
    },
    HubDataLoaded {
        providers: Vec<TuiProviderItem>,
        plugins: Vec<TuiPluginItem>,
        skills: Vec<TuiSkillItem>,
        memories: Vec<TuiMemoryItem>,
        mcp_servers: Vec<TuiMcpItem>,
        schedules: Vec<TuiScheduleItem>,
    },
}

impl TuiState {
    pub fn apply_event(&mut self, event: TurnEvent) {
        match event {
            TurnEvent::TextDelta(delta) => {
                if let Some(line) = self
                    .lines
                    .iter_mut()
                    .rev()
                    .find(|l| matches!(l, TranscriptLine::Assistant(_)))
                {
                    if let TranscriptLine::Assistant(text) = line {
                        text.push_str(&delta);
                    }
                } else {
                    self.lines.push(TranscriptLine::Assistant(delta));
                }
                self.scroll = 0;
            }
            TurnEvent::ThinkingDelta(delta) => {
                let last_is_thinking =
                    matches!(self.lines.last(), Some(TranscriptLine::Thinking(_)));
                if last_is_thinking {
                    if let Some(TranscriptLine::Thinking(text)) = self.lines.last_mut() {
                        text.push_str(&delta);
                    }
                } else {
                    self.lines.push(TranscriptLine::Thinking(delta));
                }
                self.scroll = 0;
            }
            TurnEvent::ToolStarted { name, args_summary } => {
                self.lines.push(TranscriptLine::Tool {
                    name,
                    status: "running".to_owned(),
                    args: args_summary,
                });
                self.scroll = 0;
            }
            TurnEvent::ToolFinished { name, is_error } => {
                let status = if is_error { "error" } else { "ok" };
                for line in self.lines.iter_mut().rev() {
                    if let TranscriptLine::Tool {
                        name: n, status: s, ..
                    } = line
                        && *n == name
                        && s == "running"
                    {
                        *s = status.to_owned();
                        break;
                    }
                }
                self.scroll = 0;
            }
            TurnEvent::ToolOutput { name, output } => {
                if let Some((idx, _)) =
                    self.lines.iter().enumerate().rev().find(
                        |(_, l)| matches!(l, TranscriptLine::Tool { name: n, .. } if n == &name),
                    )
                {
                    self.tool_outputs
                        .insert(idx, (output, self.show_tool_outputs));
                }
                self.scroll = 0;
            }
            TurnEvent::SteerApplied(text) => {
                self.lines
                    .push(TranscriptLine::System(format!("[steer applied] {text}")));
                self.scroll = 0;
            }
            TurnEvent::WorkspaceFilesLoaded(files) => {
                self.workspace_files = files;
            }
            TurnEvent::FilePreviewLoaded {
                path,
                content,
                git_status,
            } => {
                self.file_preview_path = path;
                self.file_preview_content = content;
                self.file_git_status = git_status;
            }
            TurnEvent::UsageUpdated {
                prompt_tokens,
                completion_tokens,
                cached_tokens,
            } => {
                self.total_prompt_tokens = self.total_prompt_tokens.saturating_add(prompt_tokens);
                self.total_completion_tokens = self
                    .total_completion_tokens
                    .saturating_add(completion_tokens);
                self.total_cached_tokens = self.total_cached_tokens.saturating_add(cached_tokens);
            }
            TurnEvent::SubagentsLoaded(items) => {
                self.subagents = items;
            }
            TurnEvent::ApprovalRequested {
                tool,
                arguments_summary,
            } => {
                self.pending_approval = Some(PendingApproval {
                    tool,
                    arguments_summary,
                });
            }
            TurnEvent::TurnFinished { summary } => {
                self.running = false;
                self.cancelling = false;
                if !summary.is_empty() {
                    self.last_usage = summary.clone();
                    self.lines.push(TranscriptLine::System(summary));
                }
                self.scroll = 0;
            }
            TurnEvent::TurnFailed { message } => {
                self.running = false;
                self.cancelling = false;
                self.lines
                    .push(TranscriptLine::System(format!("error: {message}")));
                self.scroll = 0;
            }
            TurnEvent::SessionsLoaded(sessions) => {
                self.set_sessions(sessions);
            }
            TurnEvent::SessionActivated { session_id } => {
                self.active_session = Some(session_id);
                if let Some(pos) = self.sessions.iter().position(|s| s.id == session_id) {
                    self.selected = pos;
                }
            }
            TurnEvent::Notice(text) => {
                self.lines.push(TranscriptLine::System(text));
            }
            TurnEvent::LiveModelsFetched {
                provider_id,
                models,
                error,
            } => {
                if let Some(err) = error {
                    self.modal_status = format!("refresh failed: {err}");
                } else {
                    self.available_models.retain(|(_, p)| p != &provider_id);
                    let count = models.len();
                    for m in models {
                        self.available_models.push((m, provider_id.clone()));
                    }
                    self.modal_status = format!("loaded {count} models from {provider_id}");
                }
            }
            TurnEvent::HubDataLoaded {
                providers,
                plugins,
                skills,
                memories,
                mcp_servers,
                schedules,
            } => {
                self.providers = providers;
                self.plugins = plugins;
                self.skills = skills;
                self.memories = memories;
                self.mcp_servers = mcp_servers;
                self.schedules = schedules;
                let count = self.modal_item_count();
                if self.modal_selected >= count {
                    self.modal_selected = count.saturating_sub(1);
                }
            }
        }
    }
}
