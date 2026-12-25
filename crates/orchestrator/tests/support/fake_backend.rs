use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::Mutex;

use hypersession_core::{DispatchMode, PendingQuestion, Worker};
use hypersession_terminal::{
    AnswerDeliveryMethod, AnswerQuestionResult, CliControlAction, DiscoveredWorker, SkillEntry,
    SpawnWorkerRequest, SpawnedWorkerHandle, TransportError, WorkerBackend, WorkerContext,
    WorkerLivenessReport, answer_worker_question_with_cli, read_transcript_tail,
    resolve_transcript_path,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DispatchCall {
    pub worker_id: String,
    pub message: String,
    pub mode: DispatchMode,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControlCall {
    pub worker_id: String,
    pub action: CliControlAction,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AnswerCall {
    pub worker_id: String,
    pub question_id: String,
    pub answer: String,
}

#[derive(Default)]
pub struct FakeWorkerBackend {
    pub discovered: Mutex<Vec<DiscoveredWorker>>,
    pub dead_worker_ids: Mutex<Vec<String>>,
    pub spawned: Mutex<Vec<SpawnWorkerRequest>>,
    pub next_spawn_pid: Mutex<u32>,
    pub spawn_with_kitty: Mutex<bool>,
    pub dispatches: Mutex<Vec<DispatchCall>>,
    pub slash_dispatches: Mutex<Vec<DispatchCall>>,
    pub skills: Mutex<Vec<SkillEntry>>,
    pub cancels: Mutex<Vec<String>>,
    pub controls: Mutex<Vec<ControlCall>>,
    pub answers: Mutex<Vec<AnswerCall>>,
    pub models: Mutex<Vec<String>>,
    pub presented_worker_ids: Mutex<Vec<String>>,
    pub focus_map: Mutex<HashMap<String, bool>>,
    pub screen_text: Mutex<String>,
    pub screens: Mutex<VecDeque<String>>,
    pub fallback_answer_mode: Mutex<bool>,
    pub answer_results: Mutex<VecDeque<AnswerQuestionResult>>,
}

#[allow(dead_code)]
impl FakeWorkerBackend {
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

    pub fn set_worker_focused(&self, worker_id: &str, focused: bool) {
        self.focus_map
            .lock()
            .unwrap()
            .insert(worker_id.to_string(), focused);
    }
}

#[async_trait::async_trait]
impl WorkerBackend for FakeWorkerBackend {
    async fn discover_for_reconcile(
        &self,
        _existing: &[Worker],
    ) -> Result<WorkerLivenessReport, TransportError> {
        Ok(WorkerLivenessReport {
            discovered: self.discovered.lock().unwrap().clone(),
            dead_worker_ids: self.dead_worker_ids.lock().unwrap().clone(),
        })
    }

    async fn spawn_worker(
        &self,
        request: &SpawnWorkerRequest,
    ) -> Result<SpawnedWorkerHandle, TransportError> {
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
        Ok(SpawnedWorkerHandle {
            pid,
            proc_start_time: None,
            kitty_socket: with_kitty.then(|| "unix:/tmp/fake-kitty".to_string()),
            kitty_window_id: with_kitty.then(|| (pid - 5000) as u64),
            session_id: None,
            transcript_path: None,
        })
    }

    async fn dispatch(
        &self,
        worker: &Worker,
        message: &str,
        mode: DispatchMode,
    ) -> Result<(), TransportError> {
        self.dispatches.lock().unwrap().push(DispatchCall {
            worker_id: worker.id.clone(),
            message: message.to_string(),
            mode,
        });
        Ok(())
    }

    async fn answer_question(
        &self,
        worker: &Worker,
        question: &PendingQuestion,
        answer: &str,
    ) -> Result<AnswerQuestionResult, TransportError> {
        self.answers.lock().unwrap().push(AnswerCall {
            worker_id: worker.id.clone(),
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
                used_other: false,
                used_fallback: true,
                delivery_method: AnswerDeliveryMethod::EscapeDispatchFallback,
            })
        } else {
            let _ = answer_worker_question_with_cli;
            Ok(AnswerQuestionResult {
                matched_option: matched,
                used_other: false,
                used_fallback: false,
                delivery_method: AnswerDeliveryMethod::OptionKeypress,
            })
        }
    }

    async fn cancel(&self, worker: &Worker) -> Result<(), TransportError> {
        self.cancels.lock().unwrap().push(worker.id.clone());
        Ok(())
    }

    async fn control(
        &self,
        worker: &Worker,
        action: &CliControlAction,
    ) -> Result<(), TransportError> {
        self.controls.lock().unwrap().push(ControlCall {
            worker_id: worker.id.clone(),
            action: action.clone(),
        });
        Ok(())
    }

    async fn list_models(&self, _workers: &[Worker]) -> Result<Vec<String>, TransportError> {
        Ok(self.models.lock().unwrap().clone())
    }

    async fn list_skills(&self, _worker: &Worker) -> Result<Vec<SkillEntry>, TransportError> {
        Ok(self.skills.lock().unwrap().clone())
    }

    async fn dispatch_slash_command(
        &self,
        worker: &Worker,
        command_text: &str,
        mode: DispatchMode,
    ) -> Result<(), TransportError> {
        self.slash_dispatches.lock().unwrap().push(DispatchCall {
            worker_id: worker.id.clone(),
            message: command_text.to_string(),
            mode,
        });
        Ok(())
    }

    async fn read_context(
        &self,
        worker: &Worker,
        max_turns: usize,
    ) -> Result<WorkerContext, TransportError> {
        if let Some(path) = resolve_transcript_path(worker) {
            let entries = read_transcript_tail(worker.cli, &path, max_turns).map_err(|err| {
                TransportError::Other(format!("failed to read transcript {}: {err}", path.display()))
            })?;
            return Ok(WorkerContext::Transcript { path, entries });
        }
        let screen = self
            .screens
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| self.screen_text.lock().unwrap().clone());
        Ok(WorkerContext::ScreenText { text: screen })
    }

    async fn present_worker(&self, worker: &Worker) -> Result<(), TransportError> {
        self.presented_worker_ids
            .lock()
            .unwrap()
            .push(worker.id.clone());
        Ok(())
    }

    async fn close_worker(&self, _worker: &Worker) -> Result<(), TransportError> {
        Ok(())
    }

    async fn is_worker_focused(&self, worker: &Worker) -> Option<bool> {
        self.focus_map.lock().unwrap().get(&worker.id).copied()
    }
}

#[allow(dead_code)]
pub fn sample_worker(id: &str, cli: hypersession_core::WorkerCli, pid: u32) -> Worker {
    Worker {
        id: id.to_string(),
        cli,
        name: id.to_string(),
        adopted: false,
        pid,
        proc_start_time: None,
        kitty_socket: None,
        kitty_window_id: None,
        session_id: None,
        transcript_path: None,
        repo_path: PathBuf::from("/tmp/repo"),
        worktree_path: None,
        branch_name: None,
        model: None,
        status: hypersession_core::WorkerStatus::Idle,
        last_summary: None,
        needs_from_user: None,
        pending_question: None,
        last_turn_source: None,
        last_cursor: None,
        created_at: "2026-12-24T00:00:00Z".to_string(),
        updated_at: "2026-12-24T00:00:00Z".to_string(),
    }
}
