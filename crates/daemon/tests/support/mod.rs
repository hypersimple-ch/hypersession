use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use hypersession_core::{DispatchMode, PendingQuestion, Agent};
use hypersession_terminal::{
    AnswerDeliveryMethod, AnswerQuestionResult, CliControlAction, DiscoveredAgent,
    RestoreAgentRequest, SpawnAgentRequest, SpawnedAgentHandle, TransportError, AgentBackend,
    AgentContext, AgentLivenessReport, answer_agent_question_with_cli, read_transcript_tail,
    resolve_transcript_path,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchCall {
    pub agent_id: String,
    pub message: String,
    pub mode: DispatchMode,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlCall {
    pub agent_id: String,
    pub action: CliControlAction,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnswerCall {
    pub agent_id: String,
    pub question_id: String,
    pub answer: String,
}

pub type CloseHook =
    Arc<dyn Fn(Agent) -> Pin<Box<dyn Future<Output = ()> + Send>> + Send + Sync>;

#[derive(Default)]
pub struct FakeAgentBackend {
    pub discovered: Mutex<Vec<DiscoveredAgent>>,
    pub dead_agent_ids: Mutex<Vec<String>>,
    pub cleanly_exited_agent_ids: Mutex<Vec<String>>,
    pub spawned: Mutex<Vec<SpawnAgentRequest>>,
    pub restored: Mutex<Vec<RestoreAgentRequest>>,
    pub restore_error: Mutex<Option<String>>,
    pub next_spawn_pid: Mutex<u32>,
    pub spawn_with_kitty: Mutex<bool>,
    pub dispatches: Mutex<Vec<DispatchCall>>,
    pub cancels: Mutex<Vec<String>>,
    pub controls: Mutex<Vec<ControlCall>>,
    pub answers: Mutex<Vec<AnswerCall>>,
    pub models: Mutex<Vec<String>>,
    pub presented_agent_ids: Mutex<Vec<String>>,
    pub closed_agent_ids: Mutex<Vec<String>>,
    pub focus_map: Mutex<HashMap<String, bool>>,
    pub screen_text: Mutex<String>,
    pub screens: Mutex<VecDeque<String>>,
    pub fallback_answer_mode: Mutex<bool>,
    pub answer_results: Mutex<VecDeque<AnswerQuestionResult>>,
    pub on_close: Mutex<Option<CloseHook>>,
    pub reconcile_entered: Mutex<Option<Arc<tokio::sync::Notify>>>,
    pub reconcile_release: Mutex<Option<Arc<tokio::sync::Notify>>>,
}

#[allow(dead_code)]
impl FakeAgentBackend {
    pub fn with_kitty_spawn(self) -> Self {
        *self.spawn_with_kitty.lock().unwrap() = true;
        *self.next_spawn_pid.lock().unwrap() = 5100;
        self
    }

    pub fn with_screen_text(text: &str) -> Self {
        Self {
            screen_text: Mutex::new(text.to_string()),
            ..Default::default()
        }
    }

    pub fn set_agent_focused(&self, agent_id: &str, focused: bool) {
        self.focus_map
            .lock()
            .unwrap()
            .insert(agent_id.to_string(), focused);
    }
}

#[async_trait::async_trait]
impl AgentBackend for FakeAgentBackend {
    async fn discover_for_reconcile(
        &self,
        _existing: &[Agent],
    ) -> Result<AgentLivenessReport, TransportError> {
        let entered = self.reconcile_entered.lock().unwrap().clone();
        let release = self.reconcile_release.lock().unwrap().clone();
        if let Some(entered) = entered {
            entered.notify_one();
        }
        if let Some(release) = release {
            release.notified().await;
        }
        Ok(AgentLivenessReport {
            discovered: self.discovered.lock().unwrap().clone(),
            dead_agent_ids: self.dead_agent_ids.lock().unwrap().clone(),
            cleanly_exited_agent_ids: self.cleanly_exited_agent_ids.lock().unwrap().clone(),
        })
    }

    async fn spawn_agent(
        &self,
        request: &SpawnAgentRequest,
    ) -> Result<SpawnedAgentHandle, TransportError> {
        self.spawned.lock().unwrap().push(request.clone());
        let mut next = self.next_spawn_pid.lock().unwrap();
        let pid = if *next == 0 {
            *next = 5101;
            5100
        } else {
            let cur = *next;
            *next += 1;
            cur
        };
        let with_kitty = *self.spawn_with_kitty.lock().unwrap();
        Ok(SpawnedAgentHandle {
            pid,
            proc_start_time: None,
            kitty_socket: with_kitty.then(|| "unix:/tmp/fake-kitty".to_string()),
            kitty_window_id: with_kitty.then(|| (pid - 5000) as u64),
            session_id: None,
            transcript_path: None,
        })
    }

    async fn restore_agent(
        &self,
        request: &RestoreAgentRequest,
    ) -> Result<SpawnedAgentHandle, TransportError> {
        self.restored.lock().unwrap().push(request.clone());
        if let Some(err) = self.restore_error.lock().unwrap().clone() {
            return Err(TransportError::Other(err));
        }
        let mut next = self.next_spawn_pid.lock().unwrap();
        let pid = if *next == 0 {
            *next = 6101;
            6100
        } else {
            let cur = *next;
            *next += 1;
            cur
        };
        let with_kitty = *self.spawn_with_kitty.lock().unwrap();
        Ok(SpawnedAgentHandle {
            pid,
            proc_start_time: Some(777),
            kitty_socket: with_kitty.then(|| "unix:/tmp/fake-kitty".to_string()),
            kitty_window_id: with_kitty.then(|| (pid - 5000) as u64),
            session_id: request.session_id.clone(),
            transcript_path: None,
        })
    }

    async fn dispatch(
        &self,
        agent: &Agent,
        message: &str,
        mode: DispatchMode,
    ) -> Result<(), TransportError> {
        self.dispatches.lock().unwrap().push(DispatchCall {
            agent_id: agent.id.clone(),
            message: message.to_string(),
            mode,
        });
        Ok(())
    }

    async fn answer_question(
        &self,
        agent: &Agent,
        question: &PendingQuestion,
        answer: &str,
    ) -> Result<AnswerQuestionResult, TransportError> {
        self.answers.lock().unwrap().push(AnswerCall {
            agent_id: agent.id.clone(),
            question_id: question.request_id.clone(),
            answer: answer.to_string(),
        });
        if let Some(res) = self.answer_results.lock().unwrap().pop_front() {
            return Ok(res);
        }
        let use_fallback = *self.fallback_answer_mode.lock().unwrap();
        let matched = hypersession_terminal::match_question_option(question, answer);
        if use_fallback {
            Ok(AnswerQuestionResult {
                matched_option: matched,
                matched_options: Vec::new(),
                used_other: false,
                used_fallback: true,
                delivery_method: AnswerDeliveryMethod::EscapeDispatchFallback,
                answered_count: question.remaining_count(),
                remaining_count: 0,
                confirmed_submit: false,
            })
        } else {
            let _ = answer_agent_question_with_cli;
            let item = question.current_item();
            let multi_matched = item
                .as_ref()
                .map(|it| {
                    hypersession_terminal::match_item_multi_options(
                        it,
                        &hypersession_terminal::QuestionAnswerInput::text(answer),
                    )
                })
                .unwrap_or_default();
            let is_multi = item.as_ref().is_some_and(|it| it.multi_select);
            let used_other = if is_multi {
                multi_matched.is_empty()
            } else {
                matched
                    .as_ref()
                    .is_none_or(|m| hypersession_terminal::is_other_option(&m.option))
            };
            let delivery_method = if used_other {
                AnswerDeliveryMethod::OtherBracketedPaste
            } else {
                AnswerDeliveryMethod::OptionKeypress
            };
            Ok(AnswerQuestionResult {
                matched_option: if is_multi {
                    multi_matched.first().cloned()
                } else {
                    matched
                },
                matched_options: if is_multi { multi_matched } else { Vec::new() },
                used_other,
                used_fallback: false,
                delivery_method,
                answered_count: 1,
                remaining_count: question.remaining_count().saturating_sub(1),
                confirmed_submit: false,
            })
        }
    }

    async fn cancel(&self, agent: &Agent) -> Result<(), TransportError> {
        self.cancels.lock().unwrap().push(agent.id.clone());
        Ok(())
    }

    async fn control(
        &self,
        agent: &Agent,
        action: &CliControlAction,
    ) -> Result<(), TransportError> {
        self.controls.lock().unwrap().push(ControlCall {
            agent_id: agent.id.clone(),
            action: action.clone(),
        });
        Ok(())
    }

    async fn list_models(&self, _agents: &[Agent]) -> Result<Vec<String>, TransportError> {
        Ok(self.models.lock().unwrap().clone())
    }

    async fn read_context(
        &self,
        agent: &Agent,
        max_turns: usize,
    ) -> Result<AgentContext, TransportError> {
        if let Some(path) = resolve_transcript_path(agent) {
            let entries = read_transcript_tail(agent.cli, &path, max_turns).map_err(|err| {
                TransportError::Other(format!("failed to read transcript {}: {err}", path.display()))
            })?;
            return Ok(AgentContext::Transcript { path, entries });
        }
        let screen = self
            .screens
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| self.screen_text.lock().unwrap().clone());
        Ok(AgentContext::ScreenText { text: screen })
    }

    async fn present_agent(&self, agent: &Agent) -> Result<(), TransportError> {
        self.presented_agent_ids
            .lock()
            .unwrap()
            .push(agent.id.clone());
        Ok(())
    }

    async fn close_agent(&self, agent: &Agent) -> Result<(), TransportError> {
        self.closed_agent_ids
            .lock()
            .unwrap()
            .push(agent.id.clone());
        let hook = self.on_close.lock().unwrap().clone();
        if let Some(hook) = hook {
            hook(agent.clone()).await;
        }
        Ok(())
    }

    async fn is_agent_focused(&self, agent: &Agent) -> Option<bool> {
        self.focus_map.lock().unwrap().get(&agent.id).copied()
    }
}

#[allow(dead_code)]
pub fn sample_agent(id: &str, cli: hypersession_core::AgentCli, pid: u32) -> Agent {
    Agent {
        id: id.to_string(),
        cli,
        name: id.to_string(),
        adopted: false,
        pid,
        proc_start_time: None,
        kitty_socket: None,
        kitty_window_id: None,
        session_id: None,
        session_name: None,
        transcript_path: None,
        repo_path: PathBuf::from("/tmp/repo"),
        worktree_path: None,
        branch_name: None,
        model: None,
        status: hypersession_core::AgentStatus::Idle,
        previous_status: None,
        attention_since: None,
        last_summary: None,
        needs_from_user: None,
        pending_question: None,
        last_turn_source: None,
        last_cursor: None,
        created_at: "2026-12-24T00:00:00Z".to_string(),
        updated_at: "2026-12-24T00:00:00Z".to_string(),
    }
}
