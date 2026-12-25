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
            "archived" => Some(Self::Archived),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttentionReason {
    Completed,
    NeedsInput,
    Failed,
}

impl AttentionReason {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::NeedsInput => "needs_input",
            Self::Failed => "failed",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "completed" => Some(Self::Completed),
            "needs_input" => Some(Self::NeedsInput),
            "failed" => Some(Self::Failed),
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
pub struct PendingQuestion {
    pub request_id: String,
    pub question: String,
    #[serde(default)]
    pub options: Vec<QuestionOption>,
    #[serde(default)]
    pub multi_select: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw_html: Option<String>,
    pub created_at: String,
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
    pub status: AgentStatus,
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
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TurnBoundaryDecision {
    None,
    ConfirmNext { item: AttentionItem },
    Briefing { items: Vec<AttentionItem> },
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
#[serde(tag = "type", rename_all = "snake_case")]
pub enum CtlRequest {
    Mute,
    Unmute,
    ToggleMute,
    PttDown,
    PttUp,
    PttToggle,
    ToggleVoice,
    SwitchProvider {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        provider: Option<VoiceProvider>,
    },
    Status,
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
    },
    Err {
        error: String,
    },
}
