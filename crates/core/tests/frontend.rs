use std::path::PathBuf;
use std::sync::Mutex;

use async_trait::async_trait;
use hypersession_core::{
    Agent, AgentCli, AgentStatus, AppConfig, AttentionItem, AttentionReason, CtlRequest,
    CtlResponse, DaemonStatus, FrontendCommand, FrontendError, FrontendOutcome, FrontendSnapshot,
    OrchestratorMessage, OrchestratorRole, RestoreFailureInfo, RuntimeFrontend,
    SettingsOptionCatalog, StreamingMessage, SummarizerState, ToolSummary, VoiceProvider,
    VoiceState,
};
use tokio::sync::watch;

struct FakeFrontend {
    snapshot: Mutex<FrontendSnapshot>,
    rev_tx: watch::Sender<u64>,
}

impl FakeFrontend {
    fn new(snapshot: FrontendSnapshot) -> Self {
        let (rev_tx, _) = watch::channel(0u64);
        Self {
            snapshot: Mutex::new(snapshot),
            rev_tx,
        }
    }
}

#[async_trait]
impl RuntimeFrontend for FakeFrontend {
    fn snapshot(&self) -> FrontendSnapshot {
        self.snapshot.lock().unwrap().clone()
    }

    fn subscribe(&self) -> watch::Receiver<u64> {
        self.rev_tx.subscribe()
    }

    async fn execute(&self, command: FrontendCommand) -> Result<FrontendOutcome, FrontendError> {
        match command {
            FrontendCommand::Ctl {
                request: CtlRequest::ToggleMute,
            } => {
                let mut snap = self.snapshot.lock().unwrap();
                snap.status.muted = !snap.status.muted;
                let next = *self.rev_tx.borrow() + 1;
                let _ = self.rev_tx.send(next);
                Ok(FrontendOutcome::Ctl {
                    response: CtlResponse::Ok {
                        message: Some("toggled".into()),
                        status: Some(snap.status.clone()),
                        stopped_agents: None,
                        restored_agents: None,
                        failed_restores: None,
                    },
                })
            }
            FrontendCommand::SetToolEnabled { name, enabled } => {
                let mut snap = self.snapshot.lock().unwrap();
                let tool = snap
                    .tools
                    .iter_mut()
                    .find(|t| t.name == name)
                    .ok_or_else(|| FrontendError::new(format!("unknown tool: {name}")))?;
                tool.enabled = enabled;
                let next = *self.rev_tx.borrow() + 1;
                let _ = self.rev_tx.send(next);
                Ok(FrontendOutcome::Ack)
            }
            _ => Ok(FrontendOutcome::Ack),
        }
    }
}

fn sample_snapshot() -> FrontendSnapshot {
    FrontendSnapshot {
        status: DaemonStatus {
            pid: 1234,
            socket_path: PathBuf::from("/tmp/hs.sock"),
            voice_state: VoiceState::Standby,
            voice_enabled: true,
            provider: VoiceProvider::Openai,
            muted: false,
            ptt_active: false,
            aec_enabled: true,
            summarizer_state: SummarizerState::Up,
            focused_agent_id: Some("w-1".into()),
            agent_count: 1,
            attention_count: 1,
            context_usage: None,
        },
        agents: vec![Agent {
            id: "w-1".into(),
            cli: AgentCli::Omp,
            name: "api".into(),
            adopted: true,
            pid: 4200,
            proc_start_time: Some(99),
            kitty_socket: None,
            kitty_window_id: None,
            session_id: None,
            session_name: None,
            transcript_path: None,
            repo_path: PathBuf::from("/tmp/repo"),
            worktree_path: None,
            branch_name: Some("main".into()),
            model: None,
            effort: None,
            status: AgentStatus::Running,
            previous_status: None,
            attention_since: None,
            last_summary: Some("Working".into()),
            needs_from_user: None,
            pending_question: None,
            last_turn_source: None,
            last_cursor: None,
            created_at: "2026-12-24T00:00:00Z".into(),
            updated_at: "2026-12-24T00:00:00Z".into(),
        }],
        attention: vec![AttentionItem {
            id: "a-1".into(),
            agent_id: "w-1".into(),
            agent_name: "api".into(),
            reason: AttentionReason::NeedsInput,
            summary: "Confirm?".into(),
            needs_from_user: Some("Yes/no".into()),
            created_at: "2026-12-24T00:00:01Z".into(),
            updated_at: "2026-12-24T00:00:01Z".into(),
        }],
        messages: vec![OrchestratorMessage {
            id: "m-1".into(),
            role: OrchestratorRole::Assistant,
            text: "Ready.".into(),
            tool_name: None,
            tool_ok: None,
            provider: Some(VoiceProvider::Openai),
            created_at: "2026-12-24T00:00:02Z".into(),
            updated_at: "2026-12-24T00:00:02Z".into(),
        }],
        streaming_messages: vec![StreamingMessage {
            role: OrchestratorRole::User,
            item_id: Some("item-1".into()),
            text: "Check tests".into(),
            started_at: "2026-12-24T00:00:03Z".into(),
        }],
        tools: vec![ToolSummary {
            name: "list_agents".into(),
            group: "agents".into(),
            enabled: true,
        }],
    }
}

#[test]
fn frontend_types_roundtrip_json() {
    let snap = sample_snapshot();
    let json = serde_json::to_string(&snap).unwrap();
    let decoded: FrontendSnapshot = serde_json::from_str(&json).unwrap();
    assert_eq!(decoded, snap);

    let commands = vec![
        FrontendCommand::Ctl {
            request: CtlRequest::ToggleMute,
        },
        FrontendCommand::SwitchFocus {
            agent_id: "w-1".into(),
        },
        FrontendCommand::SpawnAgent {
            project: "api".into(),
            name: Some("api-fix".into()),
            model: None,
            cli: Some(AgentCli::Agy),
            prompt: Some("fix bug".into()),
            use_worktree: Some(true),
            branch_name: Some("fix/bug".into()),
            base_branch: Some("main".into()),
            focus: true,
        },
        FrontendCommand::SetToolEnabled {
            name: "list_agents".into(),
            enabled: false,
        },
        FrontendCommand::SetToolGroupEnabled {
            group: "agents".into(),
            enabled: true,
        },
        FrontendCommand::LoadSettings,
        FrontendCommand::SaveSettings {
            config: AppConfig::defaults(PathBuf::from("/tmp/hs.db"), PathBuf::from("/tmp/hs.sock")),
        },
        FrontendCommand::DiscoverSettingsOptions {
            config: AppConfig::defaults(PathBuf::from("/tmp/hs.db"), PathBuf::from("/tmp/hs.sock")),
        },
        FrontendCommand::RestoreAgent {
            agent_id: "w-1".into(),
            resume_turn: Some(true),
            prompt: Some("continue".into()),
            focus: false,
        },
        FrontendCommand::RestoreAllAgents {
            resume_turn: None,
            prompt: None,
        },
        FrontendCommand::ArchiveAgent {
            agent_id: "w-1".into(),
            force: true,
        },
        FrontendCommand::TuiFocusLost,
    ];
    for cmd in commands {
        let s = serde_json::to_string(&cmd).unwrap();
        let back: FrontendCommand = serde_json::from_str(&s).unwrap();
        assert_eq!(back, cmd);
    }

    // Minimal backward-compatible JSON payloads default optional fields.
    let minimal_restore: FrontendCommand =
        serde_json::from_str(r#"{"type":"restore_agent","agent_id":"w-1"}"#).unwrap();
    assert_eq!(
        minimal_restore,
        FrontendCommand::RestoreAgent {
            agent_id: "w-1".into(),
            resume_turn: None,
            prompt: None,
            focus: true,
        }
    );
    let minimal_restore_all: FrontendCommand =
        serde_json::from_str(r#"{"type":"restore_all_agents"}"#).unwrap();
    assert_eq!(
        minimal_restore_all,
        FrontendCommand::RestoreAllAgents {
            resume_turn: None,
            prompt: None,
        }
    );
    let minimal_archive: FrontendCommand =
        serde_json::from_str(r#"{"type":"archive_agent","agent_id":"w-1"}"#).unwrap();
    assert_eq!(
        minimal_archive,
        FrontendCommand::ArchiveAgent {
            agent_id: "w-1".into(),
            force: false,
        }
    );

    let outcomes = vec![
        FrontendOutcome::Ack,
        FrontendOutcome::Ctl {
            response: CtlResponse::Ok {
                message: Some("ok".into()),
                status: None,
                stopped_agents: None,
                restored_agents: None,
                failed_restores: None,
            },
        },
        FrontendOutcome::AgentSpawned {
            agent: snap.agents[0].clone(),
        },
        FrontendOutcome::AgentRestored {
            agent: snap.agents[0].clone(),
        },
        FrontendOutcome::AgentsRestored {
            restored: vec![snap.agents[0].clone()],
            failed: vec![RestoreFailureInfo {
                agent_id: "w-2".into(),
                name: "broken".into(),
                error: "missing dir".into(),
            }],
        },
        FrontendOutcome::AgentArchived {
            agent: snap.agents[0].clone(),
        },
        FrontendOutcome::SettingsLoaded {
            config: AppConfig::defaults(PathBuf::from("/tmp/hs.db"), PathBuf::from("/tmp/hs.sock")),
        },
        FrontendOutcome::SettingsOptionsDiscovered {
            options: SettingsOptionCatalog::default(),
        },
    ];
    for outcome in outcomes {
        let s = serde_json::to_string(&outcome).unwrap();
        let back: FrontendOutcome = serde_json::from_str(&s).unwrap();
        assert_eq!(back, outcome);
    }

    let minimal_batch: FrontendOutcome =
        serde_json::from_str(r#"{"kind":"agents_restored","restored":[]}"#).unwrap();
    assert_eq!(
        minimal_batch,
        FrontendOutcome::AgentsRestored {
            restored: Vec::new(),
            failed: Vec::new(),
        }
    );

    let err = FrontendError::new("boom");
    let err_json = serde_json::to_string(&err).unwrap();
    let err_back: FrontendError = serde_json::from_str(&err_json).unwrap();
    assert_eq!(err_back, err);
    assert_eq!(err_back.to_string(), "boom");
}

#[tokio::test]
async fn runtime_frontend_snapshot_subscribe_and_execute() {
    let frontend = FakeFrontend::new(sample_snapshot());
    let mut rx = frontend.subscribe();
    assert_eq!(*rx.borrow_and_update(), 0);

    let outcome = frontend
        .execute(FrontendCommand::Ctl {
            request: CtlRequest::ToggleMute,
        })
        .await
        .unwrap();
    assert!(matches!(outcome, FrontendOutcome::Ctl { .. }));
    assert!(rx.has_changed().unwrap());
    assert!(frontend.snapshot().status.muted);

    let _ = rx.borrow_and_update();
    frontend
        .execute(FrontendCommand::SetToolEnabled {
            name: "list_agents".into(),
            enabled: false,
        })
        .await
        .unwrap();
    assert!(rx.has_changed().unwrap());
    assert!(!frontend.snapshot().tools[0].enabled);

    let err = frontend
        .execute(FrontendCommand::SetToolEnabled {
            name: "missing".into(),
            enabled: false,
        })
        .await
        .unwrap_err();
    assert!(err.message.contains("missing"));
}
