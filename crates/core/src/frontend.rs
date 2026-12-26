use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use tokio::sync::watch;

use crate::{
    Agent, AgentCli, AppConfig, AttentionItem, CtlRequest, CtlResponse, DaemonStatus,
    OrchestratorMessage, OrchestratorRole, RestoreFailureInfo, SettingsOptionCatalog,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamingMessage {
    pub role: OrchestratorRole,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub item_id: Option<String>,
    pub text: String,
    pub started_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolSummary {
    pub name: String,
    pub group: String,
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FrontendSnapshot {
    pub status: DaemonStatus,
    pub agents: Vec<Agent>,
    pub attention: Vec<AttentionItem>,
    pub messages: Vec<OrchestratorMessage>,
    pub streaming_messages: Vec<StreamingMessage>,
    #[serde(default)]
    pub tools: Vec<ToolSummary>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FrontendCommand {
    Ctl {
        request: CtlRequest,
    },
    SwitchFocus {
        agent_id: String,
    },
    SpawnAgent {
        project: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cli: Option<AgentCli>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        use_worktree: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch_name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base_branch: Option<String>,
        #[serde(default = "default_true")]
        focus: bool,
    },
    SetToolEnabled {
        name: String,
        enabled: bool,
    },
    SetToolGroupEnabled {
        group: String,
        enabled: bool,
    },
    LoadSettings,
    SaveSettings {
        config: AppConfig,
    },
    DiscoverSettingsOptions {
        config: AppConfig,
    },
    RestoreAgent {
        agent_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resume_turn: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt: Option<String>,
        #[serde(default = "default_true")]
        focus: bool,
    },
    RestoreAllAgents {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resume_turn: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        prompt: Option<String>,
    },
    ArchiveAgent {
        agent_id: String,
        #[serde(default)]
        force: bool,
    },
    TuiFocusLost,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum FrontendOutcome {
    Ack,
    Ctl { response: CtlResponse },
    AgentSpawned { agent: Agent },
    AgentRestored { agent: Agent },
    AgentsRestored {
        restored: Vec<Agent>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        failed: Vec<RestoreFailureInfo>,
    },
    AgentArchived { agent: Agent },
    SettingsLoaded { config: AppConfig },
    SettingsOptionsDiscovered { options: SettingsOptionCatalog },
}

#[derive(Debug, Clone, PartialEq, Eq, Error, Serialize, Deserialize)]
#[error("{message}")]
pub struct FrontendError {
    pub message: String,
}

impl FrontendError {
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
        }
    }
}

#[async_trait]
pub trait RuntimeFrontend: Send + Sync {
    fn snapshot(&self) -> FrontendSnapshot;
    fn subscribe(&self) -> watch::Receiver<u64>;
    async fn execute(&self, command: FrontendCommand) -> Result<FrontendOutcome, FrontendError>;
}
