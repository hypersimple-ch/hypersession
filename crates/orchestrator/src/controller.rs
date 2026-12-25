use std::path::PathBuf;
use std::sync::Arc;

use async_trait::async_trait;
use hypersession_core::{
    AppConfig, CtlResponse, FrontendCommand, FrontendError, FrontendOutcome, FrontendSnapshot,
    RuntimeFrontend, default_db_path, default_socket_path,
};
use hypersession_daemon::{CreateAgentParams, DaemonRuntime, RestoreAgentParams};
use hypersession_tools::ToolRegistry;
use tokio::sync::watch;
use tokio::task::JoinHandle;

/// Concrete `RuntimeFrontend` controller unifying `DaemonRuntime`, `ToolRegistry`,
/// and Orchestrator runtime state (including `ToolSummary` entries and streaming messages).
pub struct OrchestratorController {
    runtime: Arc<DaemonRuntime>,
    registry: Arc<ToolRegistry>,
    db_path: PathBuf,
    socket_path: PathBuf,
    revision_tx: watch::Sender<u64>,
    forwarder: Option<JoinHandle<()>>,
}

impl OrchestratorController {
    pub fn new(runtime: Arc<DaemonRuntime>, registry: Arc<ToolRegistry>) -> Self {
        Self::with_paths(
            runtime,
            registry,
            default_db_path(None, None),
            default_socket_path(None),
        )
    }

    pub fn with_paths(
        runtime: Arc<DaemonRuntime>,
        registry: Arc<ToolRegistry>,
        db_path: PathBuf,
        socket_path: PathBuf,
    ) -> Self {
        let (revision_tx, _) = watch::channel(0u64);
        let forwarder = Self::spawn_forwarder(&runtime, &registry, revision_tx.clone());
        Self {
            runtime,
            registry,
            db_path,
            socket_path,
            revision_tx,
            forwarder,
        }
    }

    pub fn runtime(&self) -> &Arc<DaemonRuntime> {
        &self.runtime
    }

    pub fn registry(&self) -> &Arc<ToolRegistry> {
        &self.registry
    }

    fn spawn_forwarder(
        runtime: &Arc<DaemonRuntime>,
        registry: &Arc<ToolRegistry>,
        revision_tx: watch::Sender<u64>,
    ) -> Option<JoinHandle<()>> {
        let handle = tokio::runtime::Handle::try_current().ok()?;
        let mut rt_rx = runtime.subscribe();
        let mut reg_rx = registry.subscribe();
        Some(handle.spawn(async move {
            loop {
                tokio::select! {
                    res = rt_rx.changed() => {
                        if res.is_err() {
                            break;
                        }
                        let _ = rt_rx.borrow_and_update();
                        revision_tx.send_modify(|r| *r += 1);
                    }
                    res = reg_rx.changed() => {
                        if res.is_err() {
                            break;
                        }
                        let _ = reg_rx.borrow_and_update();
                        revision_tx.send_modify(|r| *r += 1);
                    }
                }
            }
        }))
    }

    fn notify_changed(&self) {
        self.revision_tx.send_modify(|r| *r += 1);
    }
}

impl Drop for OrchestratorController {
    fn drop(&mut self) {
        if let Some(handle) = self.forwarder.take() {
            handle.abort();
        }
    }
}

#[async_trait]
impl RuntimeFrontend for OrchestratorController {
    fn snapshot(&self) -> FrontendSnapshot {
        let snap = self.runtime.snapshot();
        FrontendSnapshot {
            status: snap.status,
            agents: snap.agents,
            attention: snap.attention,
            messages: snap.messages,
            streaming_messages: snap.streaming_messages,
            tools: self.registry.summaries(),
        }
    }

    fn subscribe(&self) -> watch::Receiver<u64> {
        self.revision_tx.subscribe()
    }

    async fn execute(&self, command: FrontendCommand) -> Result<FrontendOutcome, FrontendError> {
        match command {
            FrontendCommand::Ctl { request } => {
                let response = self.runtime.handle_request(request);
                match &response {
                    CtlResponse::Err { error } => return Err(FrontendError::new(error.clone())),
                    CtlResponse::Ok { .. } => {
                        self.notify_changed();
                        Ok(FrontendOutcome::Ctl { response })
                    }
                }
            }
            FrontendCommand::SwitchFocus { agent_id } => {
                self.runtime
                    .switch_focus(&agent_id)
                    .await
                    .map_err(|err| FrontendError::new(err.to_string()))?;
                self.notify_changed();
                Ok(FrontendOutcome::Ack)
            }
            FrontendCommand::AcknowledgeAttention { agent_id } => {
                let acknowledged = self
                    .runtime
                    .acknowledge_attention(&agent_id)
                    .map_err(|err| FrontendError::new(err.to_string()))?;
                self.notify_changed();
                Ok(FrontendOutcome::AttentionAcknowledged { acknowledged })
            }
            FrontendCommand::SpawnAgent {
                project,
                name,
                model,
                cli,
                prompt,
                use_worktree,
                branch_name,
                base_branch,
                focus,
            } => {
                let agent = self
                    .runtime
                    .create_agent(CreateAgentParams {
                        project,
                        cli,
                        name,
                        model,
                        prompt,
                        use_worktree,
                        branch_name,
                        base_branch,
                        focus,
                    })
                    .await
                    .map_err(|err| FrontendError::new(err.to_string()))?;
                self.notify_changed();
                Ok(FrontendOutcome::AgentSpawned { agent })
            }
            FrontendCommand::SetToolEnabled { name, enabled } => {
                self.registry
                    .set_tool_enabled(&name, enabled)
                    .map_err(FrontendError::new)?;
                self.notify_changed();
                Ok(FrontendOutcome::Ack)
            }
            FrontendCommand::SetToolGroupEnabled { group, enabled } => {
                self.registry
                    .set_group_enabled(&group, enabled)
                    .map_err(FrontendError::new)?;
                self.notify_changed();
                Ok(FrontendOutcome::Ack)
            }
            FrontendCommand::LoadSettings => {
                let config = self
                    .runtime
                    .store()
                    .load_settings(&self.db_path, &self.socket_path)
                    .map_err(|err| FrontendError::new(err.to_string()))?
                    .unwrap_or_else(|| {
                        AppConfig::defaults(self.db_path.clone(), self.socket_path.clone())
                    });
                Ok(FrontendOutcome::SettingsLoaded { config })
            }
            FrontendCommand::SaveSettings { config } => {
                let prev_shortcut = self
                    .runtime
                    .store()
                    .load_settings(&self.db_path, &self.socket_path)
                    .ok()
                    .flatten()
                    .map(|c| c.tui_focus_shortcut);
                self.runtime
                    .store()
                    .save_settings(&config)
                    .map_err(|err| FrontendError::new(err.to_string()))?;
                self.runtime.apply_settings_config(&config);
                if prev_shortcut.as_deref() != Some(config.tui_focus_shortcut.as_str()) {
                    self.runtime
                        .sync_tui_focus_shortcut(&config.tui_focus_shortcut)
                        .map_err(FrontendError::new)?;
                }
                self.notify_changed();
                Ok(FrontendOutcome::Ack)
            }
            FrontendCommand::RestoreAgent {
                agent_id,
                resume_turn,
                prompt,
                focus,
            } => {
                let agent = self
                    .runtime
                    .restore_agent(RestoreAgentParams {
                        agent: Some(agent_id),
                        resume_turn,
                        prompt,
                        focus,
                    })
                    .await
                    .map_err(|err| FrontendError::new(err.to_string()))?;
                self.notify_changed();
                Ok(FrontendOutcome::AgentRestored { agent })
            }
            FrontendCommand::RestoreAllAgents {
                resume_turn,
                prompt,
            } => {
                let result = self
                    .runtime
                    .restore_all_interrupted(resume_turn, prompt.as_deref())
                    .await
                    .map_err(|err| FrontendError::new(err.to_string()))?;
                self.notify_changed();
                Ok(FrontendOutcome::AgentsRestored {
                    restored: result.restored,
                    failed: result.failed,
                })
            }
            FrontendCommand::ArchiveAgent { agent_id, force } => {
                let agent = self
                    .runtime
                    .archive_agent(&agent_id, force)
                    .await
                    .map_err(|err| FrontendError::new(err.to_string()))?;
                self.notify_changed();
                Ok(FrontendOutcome::AgentArchived { agent })
            }
            FrontendCommand::TuiFocusLost => {
                self.runtime.clear_previous_focus_target();
                Ok(FrontendOutcome::Ack)
            }
        }
    }
}
