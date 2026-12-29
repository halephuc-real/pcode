pub mod memory;
pub mod provider;
pub mod tools;
use std::collections::VecDeque;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use memory::AgentMemory;
pub use provider::{stream_chat, transcribe_voice};
pub use tools::{FileSnapshot, PendingApproval, ToolCall, apply_rollback, execute_tool, is_mutating_tool, prepare_approval};
pub const MAX_AGENT_STEPS: usize = 25;
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Provider {
    Anthropic,
    OpenAI,
    Gemini,
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Effort {
    Low,
    Medium,
    High,
}
impl Effort {
    pub fn label(self) -> &'static str {
        match self {
            Effort::Low => "Low",
            Effort::Medium => "Medium",
            Effort::High => "High",
        }
    }
    pub fn api_value(self) -> &'static str {
        match self {
            Effort::Low => "low",
            Effort::Medium => "medium",
            Effort::High => "high",
        }
    }
    pub fn next(self) -> Self {
        match self {
            Effort::Low => Effort::Medium,
            Effort::Medium => Effort::High,
            Effort::High => Effort::Low,
        }
    }
}
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ApprovalMode {
    Ask,
    AlwaysAllow,
}
impl ApprovalMode {
    pub fn label(self) -> &'static str {
        match self {
            ApprovalMode::Ask => "Ask",
            ApprovalMode::AlwaysAllow => "Always Allow",
        }
    }
    pub fn toggle(self) -> Self {
        match self {
            ApprovalMode::Ask => ApprovalMode::AlwaysAllow,
            ApprovalMode::AlwaysAllow => ApprovalMode::Ask,
        }
    }
}
#[derive(Clone, Copy)]
pub struct ModelSpec {
    pub id: &'static str,
    pub label: &'static str,
    pub provider: Provider,
    pub context_window: usize,
    pub supports_effort: bool,
}
pub const MODELS: &[ModelSpec] = &[
    ModelSpec { id: "claude-sonnet-4-6", label: "Claude Sonnet 4.6", provider: Provider::Anthropic, context_window: 200_000, supports_effort: true },
    ModelSpec { id: "claude-opus-4-6", label: "Claude Opus 4.6", provider: Provider::Anthropic, context_window: 200_000, supports_effort: true },
    ModelSpec { id: "gpt-5.4", label: "GPT-5.4", provider: Provider::OpenAI, context_window: 400_000, supports_effort: true },
    ModelSpec { id: "gpt-4.1", label: "GPT-4.1", provider: Provider::OpenAI, context_window: 1_000_000, supports_effort: false },
    ModelSpec { id: "gemini-2.5-pro", label: "Gemini 2.5 Pro", provider: Provider::Gemini, context_window: 1_000_000, supports_effort: true },
    ModelSpec { id: "gemini-2.5-flash", label: "Gemini 2.5 Flash", provider: Provider::Gemini, context_window: 1_000_000, supports_effort: false },
];
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Role {
    User,
    Assistant,
    Tool,
}
#[derive(Clone)]
pub struct ChatMessage {
    pub role: Role,
    pub text: String,
    pub tool_calls: Vec<ToolCall>,
    pub tool_call_id: Option<String>,
    pub tool_name: Option<String>,
    pub diff_preview: Option<String>,
}
impl ChatMessage {
    pub fn user(text: String) -> Self {
        Self { role: Role::User, text, tool_calls: Vec::new(), tool_call_id: None, tool_name: None, diff_preview: None }
    }
    pub fn assistant(text: String) -> Self {
        Self { role: Role::Assistant, text, tool_calls: Vec::new(), tool_call_id: None, tool_name: None, diff_preview: None }
    }
    pub fn tool_result(id: String, name: String, output: String, diff_preview: Option<String>) -> Self {
        Self { role: Role::Tool, text: output, tool_calls: Vec::new(), tool_call_id: Some(id), tool_name: Some(name), diff_preview }
    }
}
pub enum StreamEvent {
    Delta(String),
    ToolCalls(Vec<ToolCall>),
    Usage(usize),
    Done,
    Error(String),
}
pub struct AgentState {
    pub messages: Vec<ChatMessage>,
    pub model_index: usize,
    pub effort: Effort,
    pub approval_mode: ApprovalMode,
    pub plan_mode: bool,
    pub reported_tokens: usize,
    pub streaming: bool,
    pub listening: bool,
    pub cancel: Option<Arc<AtomicBool>>,
    pub status: Option<String>,
    pub pending_queue: VecDeque<ToolCall>,
    pub pending_approval: Option<PendingApproval>,
    pub snapshots: Vec<FileSnapshot>,
    pub memory: AgentMemory,
    pub memory_loaded: bool,
    pub step_count: usize,
}
impl Default for AgentState {
    fn default() -> Self {
        Self {
            messages: Vec::new(),
            model_index: 0,
            effort: Effort::Medium,
            approval_mode: ApprovalMode::Ask,
            plan_mode: false,
            reported_tokens: 0,
            streaming: false,
            listening: false,
            cancel: None,
            status: None,
            pending_queue: VecDeque::new(),
            pending_approval: None,
            snapshots: Vec::new(),
            memory: AgentMemory::default(),
            memory_loaded: false,
            step_count: 0,
        }
    }
}
impl AgentState {
    pub fn ensure_memory_loaded(&mut self, workspace: &Path) {
        if !self.memory_loaded {
            self.memory = AgentMemory::load(workspace);
            self.memory_loaded = true;
        }
    }
    pub fn model(&self) -> &'static ModelSpec {
        MODELS.get(self.model_index).unwrap_or(&MODELS[0])
    }
    pub fn set_model(&mut self, index: usize) {
        if index < MODELS.len() {
            self.model_index = index;
        }
    }
    pub fn cycle_effort(&mut self) {
        if self.model().supports_effort {
            self.effort = self.effort.next();
        }
    }
    pub fn toggle_approval_mode(&mut self) {
        self.approval_mode = self.approval_mode.toggle();
    }
    pub fn used_tokens(&self, draft: &str) -> usize {
        let draft_tokens = estimate_tokens(draft);
        let mem_tokens = estimate_tokens(&self.memory.pinned_markdown()) + estimate_tokens(&self.memory.working_summary()) + self.memory.checkpoints.len() * 140;
        let msg_tokens: usize = self.messages.iter().map(|m| estimate_tokens(&m.text) + 6).sum();
        if self.reported_tokens > 0 {
            self.reported_tokens.max(msg_tokens + mem_tokens) + draft_tokens
        } else {
            msg_tokens + mem_tokens + draft_tokens
        }
    }
    pub fn context_ratio(&self, draft: &str) -> f32 {
        let max = self.model().context_window.max(1) as f32;
        (self.used_tokens(draft) as f32 / max).clamp(0.0, 1.0)
    }
    pub fn context_label(&self, draft: &str) -> String {
        let used = self.used_tokens(draft);
        let max = self.model().context_window;
        let pct = (self.context_ratio(draft) * 100.0).round() as usize;
        format!("{} / {} ({pct}%)", format_tokens(used), format_tokens(max))
    }
    pub fn parse_prompt_mode(&mut self, raw: &str) -> String {
        if let Some(rest) = raw.strip_prefix("/plan") {
            let trimmed = rest.trim();
            if !trimmed.is_empty() {
                self.plan_mode = true;
                return trimmed.to_owned();
            }
        }
        self.plan_mode = false;
        raw.to_owned()
    }
    pub fn compact_now(&mut self, workspace: &Path) -> String {
        self.ensure_memory_loaded(workspace);
        match self.memory.compact_messages(&mut self.messages, workspace, false) {
            Some(id) => {
                self.reported_tokens = 0;
                format!("Compacted -> {id}")
            }
            None => "Nothing to compact".into(),
        }
    }
    pub fn rollback_last(&mut self) -> String {
        match self.snapshots.pop() {
            Some(snap) => match apply_rollback(&snap) {
                Ok(msg) => msg,
                Err(err) => err,
            },
            None => "Nothing to undo".into(),
        }
    }
    pub fn stop(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.streaming = false;
        self.pending_queue.clear();
        self.pending_approval = None;
    }
    pub fn clear(&mut self) {
        self.stop();
        self.messages.clear();
        self.snapshots.clear();
        self.memory.reset();
        self.reported_tokens = 0;
        self.step_count = 0;
        self.plan_mode = false;
        self.status = None;
    }
}
fn estimate_tokens(text: &str) -> usize {
    if text.is_empty() { 0 } else { text.len().div_ceil(4) }
}
fn format_tokens(n: usize) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}
pub fn env_key_name(provider: Provider) -> &'static str {
    match provider {
        Provider::Anthropic => "ANTHROPIC_API_KEY",
        Provider::OpenAI => "OPENAI_API_KEY",
        Provider::Gemini => "GEMINI_API_KEY",
    }
}
