use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentCli {
    Agy,
    Omp,
}

impl AgentCli {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Agy => "agy",
            Self::Omp => "omp",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "agy" => Some(Self::Agy),
            "omp" => Some(Self::Omp),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentStatus {
    Idle,
    Running,
    NeedsInput,
    Completed,
    Failed,
    Interrupted,
    Archived,
}

impl AgentStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Running => "running",
            Self::NeedsInput => "needs_input",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Interrupted => "interrupted",
            Self::Archived => "archived",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "idle" => Some(Self::Idle),
            "running" => Some(Self::Running),
            "needs_input" => Some(Self::NeedsInput),
            "completed" => Some(Self::Completed),
            "failed" => Some(Self::Failed),
            "interrupted" => Some(Self::Interrupted),
            "archived" => Some(Self::Archived),
            _ => None,
        }
    }

    pub fn is_live(self) -> bool {
        !matches!(self, Self::Archived | Self::Interrupted)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttentionReason {
    Completed,
    NeedsInput,
    Failed,
    Interrupted,
    Idle,
}

impl AttentionReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::NeedsInput => "needs_input",
            Self::Failed => "failed",
            Self::Interrupted => "interrupted",
            Self::Idle => "idle",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "completed" => Some(Self::Completed),
            "needs_input" => Some(Self::NeedsInput),
            "failed" => Some(Self::Failed),
            "interrupted" => Some(Self::Interrupted),
            "idle" => Some(Self::Idle),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VoiceProvider {
    Elevenlabs,
    Openai,
    Gemini,
}

impl VoiceProvider {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Elevenlabs => "elevenlabs",
            Self::Openai => "openai",
            Self::Gemini => "gemini",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "elevenlabs" => Some(Self::Elevenlabs),
            "openai" => Some(Self::Openai),
            "gemini" => Some(Self::Gemini),
            _ => None,
        }
    }

    pub fn other(&self) -> Self {
        match self {
            Self::Elevenlabs => Self::Openai,
            Self::Openai => Self::Gemini,
            Self::Gemini => Self::Elevenlabs,
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptClarificationMode {
    #[default]
    Live,
    Supervisor,
}

impl PromptClarificationMode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Live => "live",
            Self::Supervisor => "supervisor",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "live" => Some(Self::Live),
            "supervisor" => Some(Self::Supervisor),
            _ => None,
        }
    }

    pub fn other(&self) -> Self {
        match self {
            Self::Live => Self::Supervisor,
            Self::Supervisor => Self::Live,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VoiceState {
    Off,
    Standby,
    Listening,
    Speaking,
    Error,
}

impl VoiceState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Standby => "standby",
            Self::Listening => "listening",
            Self::Speaking => "speaking",
            Self::Error => "error",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SummarizerState {
    Up,
    Working,
    #[default]
    Down,
    Error,
}

impl SummarizerState {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Up => "up",
            Self::Working => "working",
            Self::Down => "down",
            Self::Error => "error",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DispatchMode {
    Steer,
    Queue,
    Interrupt,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TurnSource {
    Voice,
    Keyboard,
}

impl TurnSource {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Voice => "voice",
            Self::Keyboard => "keyboard",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "voice" => Some(Self::Voice),
            "keyboard" => Some(Self::Keyboard),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionOption {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub selected: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionItem {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub header: Option<String>,
    pub question: String,
    #[serde(default)]
    pub options: Vec<QuestionOption>,
    #[serde(default)]
    pub multi_select: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recommended: Option<usize>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingQuestion {
    pub request_id: String,
    pub question: String,
    #[serde(default)]
    pub options: Vec<QuestionOption>,
    #[serde(default)]
    pub multi_select: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub questions: Vec<QuestionItem>,
    #[serde(default)]
    pub current_index: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub answered: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_html: Option<String>,
    pub created_at: String,
}

impl PendingQuestion {
    /// Returns all structured questions in order, synthesizing a 1-element list from legacy
    /// top-level fields when `questions` is empty.
    pub fn effective_questions(&self) -> Vec<QuestionItem> {
        if !self.questions.is_empty() {
            return self.questions.clone();
        }
        vec![QuestionItem {
            id: None,
            header: None,
            question: self.question.clone(),
            options: self.options.clone(),
            multi_select: self.multi_select,
            recommended: None,
        }]
    }

    pub fn total_questions(&self) -> usize {
        if self.questions.is_empty() {
            1
        } else {
            self.questions.len()
        }
    }

    pub fn current_item(&self) -> Option<QuestionItem> {
        self.effective_questions().into_iter().nth(self.current_index)
    }

    pub fn remaining_items(&self) -> Vec<(usize, QuestionItem)> {
        self.effective_questions()
            .into_iter()
            .enumerate()
            .skip(self.current_index)
            .collect()
    }

    pub fn remaining_count(&self) -> usize {
        self.total_questions().saturating_sub(self.current_index)
    }

    pub fn is_multi_question(&self) -> bool {
        self.total_questions() > 1
    }

    /// Synchronizes legacy top-level fields (`question`, `options`, `multi_select`) with the
    /// active item at `current_index`.
    pub fn sync_legacy_fields(&mut self) {
        if let Some(item) = self.current_item() {
            self.question = item.question;
            self.options = item.options;
            self.multi_select = item.multi_select;
        }
    }

    /// Records the answer for the current question, advances `current_index`, and syncs legacy
    /// fields. Returns `true` if more questions remain unanswered.
    pub fn advance(&mut self, recorded_answer: String) -> bool {
        if self.questions.is_empty() {
            self.questions = self.effective_questions();
        }
        self.answered.push(recorded_answer);
        self.current_index += 1;
        self.sync_legacy_fields();
        self.current_index < self.total_questions()
    }

    /// Synchronizes `current_index` to match a manually navigated question index on screen,
    /// padding or truncating `answered` as needed and syncing legacy fields.
    /// Returns `true` if `current_index` changed.
    pub fn sync_to_index(&mut self, target_index: usize) -> bool {
        let clamped = target_index.min(self.total_questions());
        if clamped == self.current_index {
            return false;
        }
        if self.questions.is_empty() {
            self.questions = self.effective_questions();
        }
        if clamped > self.current_index {
            while self.answered.len() < clamped {
                self.answered.push("(answered manually)".to_string());
            }
        } else {
            self.answered.truncate(clamped);
        }
        self.current_index = clamped;
        self.sync_legacy_fields();
        true
    }

    /// Formats a 0-based option index inside `item` as `"1. Label"` (appending `" (Recommended)"`
    /// only when `item.recommended == Some(idx)` and the label doesn't already mention it).
    pub fn format_option_label(item: &QuestionItem, idx: usize) -> String {
        let Some(opt) = item.options.get(idx) else {
            return String::new();
        };
        let label = opt.label.trim();
        let rec_suffix = if item.recommended == Some(idx)
            && !label.to_ascii_lowercase().contains("recommended")
        {
            " (Recommended)"
        } else {
            ""
        };
        format!("{}. {label}{rec_suffix}", idx + 1)
    }

    /// Formats all options of `item` as 1-based labels (with `" (Recommended)"` where set).
    pub fn format_item_options(item: &QuestionItem) -> Vec<String> {
        (0..item.options.len())
            .map(|i| Self::format_option_label(item, i))
            .collect()
    }

    /// Renders all remaining questions and their numbered options for direct injection into
    /// Orchestrator context (Turn Boundary, Active Agents prompt, and TurnSummarizer).
    pub fn format_remaining_for_context(&self) -> String {
        let total = self.total_questions();
        let remaining = self.remaining_items();
        if remaining.is_empty() {
            return self.question.clone();
        }
        if total == 1 {
            let (_, item) = &remaining[0];
            let multi_tag = if item.multi_select {
                " [multi-select]"
            } else {
                ""
            };
            if item.options.is_empty() {
                return format!("{}{multi_tag}", item.question);
            }
            let opts = Self::format_item_options(item).join(", ");
            return format!("{}{multi_tag} | options: {opts}", item.question);
        }

        let mut lines = Vec::with_capacity(remaining.len());
        for (idx, item) in remaining {
            let active_tag = if idx == self.current_index {
                " [active]"
            } else {
                ""
            };
            let multi_tag = if item.multi_select {
                " [multi-select]"
            } else {
                ""
            };
            let header_prefix = item
                .header
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|h| format!("[{h}] "))
                .unwrap_or_default();
            if item.options.is_empty() {
                lines.push(format!(
                    "Q{}/{total}{active_tag}{multi_tag}: {header_prefix}{}",
                    idx + 1,
                    item.question
                ));
            } else {
                let opts = Self::format_item_options(&item).join(", ");
                lines.push(format!(
                    "Q{}/{total}{active_tag}{multi_tag}: {header_prefix}{} | options: {opts}",
                    idx + 1,
                    item.question
                ));
            }
        }
        lines.join("\n")
    }

    /// Formats remaining question(s) as an inline bracketed tag for Orchestrator prompt lines.
    pub fn format_prompt_tag(&self) -> String {
        if self.is_multi_question() {
            format!(
                "[questions ({}/{}):\n{}\n]",
                self.current_index + 1,
                self.total_questions(),
                self.format_remaining_for_context()
            )
        } else {
            format!("[question: {}]", self.format_remaining_for_context())
        }
    }

    /// Renders this `PendingQuestion` as compact JSON for tool outputs.
    pub fn to_compact_json(&self) -> serde_json::Value {
        use serde_json::{Map, Value, json};

        let mut pq = Map::new();
        pq.insert("question".to_string(), json!(self.question));
        let current_item = self.current_item();
        if let Some(ref item) = current_item {
            if !item.options.is_empty() {
                pq.insert("options".to_string(), json!(Self::format_item_options(item)));
            }
            if item.multi_select {
                pq.insert("multi_select".to_string(), json!(true));
            }
        } else {
            if !self.options.is_empty() {
                let options: Vec<String> = self
                    .options
                    .iter()
                    .enumerate()
                    .map(|(i, o)| format!("{}. {}", i + 1, o.label))
                    .collect();
                pq.insert("options".to_string(), json!(options));
            }
            if self.multi_select {
                pq.insert("multi_select".to_string(), json!(true));
            }
        }
        if self.is_multi_question() {
            pq.insert("question_number".to_string(), json!(self.current_index + 1));
            pq.insert("total_questions".to_string(), json!(self.total_questions()));
            let remaining: Vec<Value> = self
                .remaining_items()
                .into_iter()
                .map(|(idx, item)| {
                    let mut entry = Map::new();
                    entry.insert("number".to_string(), json!(idx + 1));
                    entry.insert("question".to_string(), json!(item.question));
                    if let Some(header) = item.header.as_deref().filter(|s| !s.is_empty()) {
                        entry.insert("header".to_string(), json!(header));
                    }
                    if !item.options.is_empty() {
                        entry.insert("options".to_string(), json!(Self::format_item_options(&item)));
                    }
                    if item.multi_select {
                        entry.insert("multi_select".to_string(), json!(true));
                    }
                    Value::Object(entry)
                })
                .collect();
            pq.insert("remaining_questions".to_string(), Value::Array(remaining));
        }
        Value::Object(pq)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Agent {
    pub id: String,
    pub cli: AgentCli,
    pub name: String,
    pub adopted: bool,
    pub pid: u32,
    pub proc_start_time: Option<u64>,
    pub kitty_socket: Option<String>,
    pub kitty_window_id: Option<u64>,
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_name: Option<String>,
    pub transcript_path: Option<PathBuf>,
    pub repo_path: PathBuf,
    pub worktree_path: Option<PathBuf>,
    pub branch_name: Option<String>,
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    pub status: AgentStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub previous_status: Option<AgentStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attention_since: Option<String>,
    pub last_summary: Option<String>,
    pub needs_from_user: Option<String>,
    pub pending_question: Option<PendingQuestion>,
    pub last_turn_source: Option<TurnSource>,
    pub last_cursor: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttentionItem {
    pub id: String,
    pub agent_id: String,
    pub agent_name: String,
    pub reason: AttentionReason,
    pub summary: String,
    pub needs_from_user: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingQuestionSummary {
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<String>,
    #[serde(default)]
    pub multi_select: bool,
    #[serde(default)]
    pub remaining_count: usize,
    #[serde(default)]
    pub total_questions: usize,
}

impl PendingQuestion {
    pub fn to_summary(&self) -> PendingQuestionSummary {
        let item = self.current_item();
        let (text, options, multi_select) = match item {
            Some(it) => (
                it.question,
                it.options.into_iter().map(|o| o.label).collect(),
                it.multi_select,
            ),
            None => (
                self.question.clone(),
                self.options.iter().map(|o| o.label.clone()).collect(),
                self.multi_select,
            ),
        };
        PendingQuestionSummary {
            text,
            options,
            multi_select,
            remaining_count: self.remaining_count(),
            total_questions: self.total_questions(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttentionCandidate {
    pub agent_id: String,
    pub agent_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_name: Option<String>,
    pub project_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch_name: Option<String>,
    pub reason: AttentionReason,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub needs_from_user: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_question: Option<PendingQuestionSummary>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunningAgentSummary {
    pub agent_id: String,
    pub agent_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_name: Option<String>,
    pub project_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TurnBoundaryDecision {
    None {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        running_agents: Vec<RunningAgentSummary>,
        #[serde(default)]
        focused_agent_waiting: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        focused_agent: Option<AttentionCandidate>,
    },
    FocusNext {
        candidate: AttentionCandidate,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrchestratorRole {
    User,
    Assistant,
    Tool,
    System,
}

impl OrchestratorRole {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::Tool => "tool",
            Self::System => "system",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "user" => Some(Self::User),
            "assistant" => Some(Self::Assistant),
            "tool" => Some(Self::Tool),
            "system" => Some(Self::System),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrchestratorMessage {
    pub id: String,
    pub role: OrchestratorRole,
    pub text: String,
    pub tool_name: Option<String>,
    pub tool_ok: Option<bool>,
    pub provider: Option<VoiceProvider>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum AgentEvent {
    Registered {
        cli: AgentCli,
        pid: u32,
        proc_start_time: Option<u64>,
        cwd: PathBuf,
        kitty_socket: Option<String>,
        kitty_window_id: Option<u64>,
        session_id: Option<String>,
        title: Option<String>,
        transcript_path: Option<PathBuf>,
    },
    TurnStarted {
        cli: AgentCli,
        pid: u32,
        source: Option<TurnSource>,
    },
    NeedsInput {
        cli: AgentCli,
        pid: u32,
        question: PendingQuestion,
    },
    QuestionAnswered {
        cli: AgentCli,
        pid: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        answer: Option<String>,
    },
    TurnCompleted {
        cli: AgentCli,
        pid: u32,
        kitty_focused: Option<bool>,
        error: Option<String>,
        canceled: bool,
        session_id: Option<String>,
    },
    Shutdown {
        cli: AgentCli,
        pid: u32,
        #[serde(default)]
        clean: bool,
    },
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextUsage {
    pub used_tokens: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limit_tokens: Option<u64>,
    #[serde(default)]
    pub prompt_tokens: u64,
    #[serde(default)]
    pub response_tokens: u64,
    #[serde(default)]
    pub total_tokens: u64,
}

impl ContextUsage {
    pub fn usage_percent(&self) -> Option<f64> {
        let limit = self.limit_tokens?;
        if limit == 0 {
            return None;
        }
        Some((self.used_tokens as f64 / limit as f64) * 100.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub pid: u32,
    pub socket_path: PathBuf,
    pub voice_state: VoiceState,
    pub voice_enabled: bool,
    pub provider: VoiceProvider,
    pub muted: bool,
    pub ptt_active: bool,
    pub aec_enabled: bool,
    #[serde(default)]
    pub summarizer_state: SummarizerState,
    pub focused_agent_id: Option<String>,
    pub agent_count: usize,
    pub attention_count: usize,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_usage: Option<ContextUsage>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestoreFailureInfo {
    pub agent_id: String,
    pub name: String,
    pub error: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CtlRequest {
    Mute,
    Unmute,
    ToggleMute,
    PttDown,
    PttUp,
    PttToggle,
    ToggleVoice,
    TogglePause,
    SwitchProvider {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<VoiceProvider>,
    },
    FocusTui,
    Status,
    ListStopped,
    Restore {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<String>,
        #[serde(default)]
        all: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resume_turn: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        focus: Option<bool>,
    },
    AgentEvent {
        event: AgentEvent,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub group: String,
    pub description: String,
    pub parameters: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum CtlResponse {
    Ok {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        status: Option<DaemonStatus>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        stopped_agents: Option<Vec<Agent>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        restored_agents: Option<Vec<Agent>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        failed_restores: Option<Vec<RestoreFailureInfo>>,
    },
    Err {
        error: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", content = "value", rename_all = "snake_case")]
pub enum CliControlAction {
    SetModel(String),
    SetEffort(String),
    TogglePlan,
    Compact,
    Clear,
}

fn default_one() -> usize {
    1
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuestionAnswerInput {
    #[serde(default)]
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<usize>,
}

impl QuestionAnswerInput {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            options: Vec::new(),
        }
    }

    pub fn single_option(index: usize, text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            options: vec![index],
        }
    }

    pub fn multi_options(options: Vec<usize>, text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            options,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MatchedOption {
    /// 1-based option index as shown in the CLI TUI prompt.
    pub index: usize,
    pub option: QuestionOption,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnswerDeliveryMethod {
    OptionKeypress,
    OtherBracketedPaste,
    EscapeDispatchFallback,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AnswerQuestionResult {
    pub matched_option: Option<MatchedOption>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub matched_options: Vec<MatchedOption>,
    pub used_other: bool,
    pub used_fallback: bool,
    pub delivery_method: AnswerDeliveryMethod,
    #[serde(default = "default_one")]
    pub answered_count: usize,
    #[serde(default)]
    pub remaining_count: usize,
    #[serde(default)]
    pub confirmed_submit: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TranscriptRole {
    User,
    Assistant,
    ToolCall,
    ToolResult,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptEntry {
    pub role: TranscriptRole,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question: Option<PendingQuestion>,
}

/// Recent Agent context returned by an Agent backend's `read_context`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AgentContext {
    Transcript {
        path: PathBuf,
        entries: Vec<TranscriptEntry>,
    },
    ScreenText {
        text: String,
    },
}
