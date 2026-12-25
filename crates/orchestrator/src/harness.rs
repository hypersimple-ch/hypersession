use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use chrono::Utc;
use hypersession_core::{
    AgentStatus, ContextUsage, OrchestratorMessage, OrchestratorRole, PromptDialogueRole,
    PromptDialogueTurn, PromptRefinementInput, PromptRefinementMode, ToolSpec, TurnSummarizer,
    VoiceProvider, VoiceState,
};
use hypersession_daemon::{DaemonRuntime, RuntimeEvent};
use hypersession_tools::{ToolContext, ToolProgressEvent, ToolRegistry};
use hypersession_voice::{
    AudioGates, AudioIo, AudioPipeline, FRAME_DURATION_MS, IdleActivityTracker,
    LocalSpeechDetector, ModelEvent, PlaybackRingBuffer, REALTIME_SAMPLE_RATE, RealtimeModel,
    RealtimeSession, StandbyQueues, VoiceError, WakeReason, compute_rms,
    open_default_audio_or_null, pcm16_le_to_f32,
};
use serde_json::Value;
use tokio::sync::{broadcast, mpsc, watch};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::{PromptProfile, build_session_config, compact_orchestrator_history};

const AUDIO_RING_CAPACITY: usize = 48_000 * 30;
const TOOL_PROGRESS_CAPACITY: usize = 128;
const HARNESS_EVENT_CAPACITY: usize = 128;
const AWAITING_TOOL_RESPONSE_TIMEOUT: Duration = Duration::from_secs(10);
const DISPATCH_DEDUP_WINDOW: Duration = Duration::from_secs(5);

#[derive(Debug, Clone)]
pub struct HarnessConfig {
    pub initial_provider: VoiceProvider,
    pub idle_sleep_ms: u64,
    pub idle_check_interval: Duration,
    /// When true, connect immediately on start (when API key is present).
    pub auto_connect: bool,
    /// When true, run the 10ms `AudioPipeline` loop using `open_default_audio_or_null()`.
    pub enable_audio_io: bool,
}

impl Default for HarnessConfig {
    fn default() -> Self {
        Self {
            initial_provider: VoiceProvider::Openai,
            idle_sleep_ms: hypersession_voice::DEFAULT_IDLE_SLEEP_MS,
            idle_check_interval: Duration::from_millis(500),
            auto_connect: false,
            enable_audio_io: true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HarnessEvent {
    Connected {
        provider: VoiceProvider,
        resumed: bool,
    },
    Slept {
        provider: VoiceProvider,
    },
    ToolProgress(ToolProgressEvent),
    ToolCompleted {
        call_id: String,
        name: String,
        ok: bool,
    },
    ToolCancelled {
        call_id: String,
        name: String,
    },
    SessionUpdated {
        provider: VoiceProvider,
        reconnected: bool,
        active_tools: usize,
    },
}

pub struct OrchestratorHarnessHandle {
    shutdown_tx: Option<watch::Sender<bool>>,
    task: Option<JoinHandle<()>>,
}

impl OrchestratorHarnessHandle {
    pub async fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(true);
        }
        if let Some(task) = self.task.take() {
            let _ = task.await;
        }
    }
}

impl Drop for OrchestratorHarnessHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(true);
        }
    }
}

struct InFlightTool {
    cancel_tx: watch::Sender<bool>,
    cancelled: bool,
    changes_focus: bool,
    done_rx: watch::Receiver<bool>,
    _task: JoinHandle<()>,
}

struct ToolCompletion {
    call_id: String,
    name: String,
    arguments: Value,
    dispatched_message: Option<String>,
    output: Value,
    cancelled: bool,
    transcript_watermark: Option<TranscriptWatermark>,
    clear_transcript_on_error: bool,
}

#[derive(Debug, Clone)]
struct RecentDispatch {
    agent_id: String,
    mode: String,
    raw_message_norm: String,
    dispatched_message_norm: String,
    output: Value,
    recorded_at: Instant,
}

fn normalize_dispatch_message(raw: &str) -> String {
    raw.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim_end_matches(|c: char| matches!(c, '.' | '!' | '?' | '…'))
        .trim()
        .to_lowercase()
}

fn has_structured_question_args(args: &Value) -> bool {
    args.get("option").is_some_and(|v| !v.is_null())
        || args.get("options").is_some_and(|v| !v.is_null())
        || args.get("answers").is_some_and(|v| !v.is_null())
}

fn dispatch_mode_str(args: &Value) -> &str {
    args.get("mode")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("steer")
}

enum ToolTranscriptPlan {
    None,
    ClearOnly {
        watermark: TranscriptWatermark,
        clear_on_error: bool,
    },
    Refine {
        mode: PromptRefinementMode,
        target_field: &'static str,
        summarizer: TurnSummarizer,
        dialogue: Vec<PromptDialogueTurn>,
        watermark: TranscriptWatermark,
    },
    /// Defers `is_dispatch_answering_question` until in-flight Focus-changing
    /// tools complete so Focus-dependent question detection uses fresh state.
    DeferredDispatch {
        runtime: Arc<DaemonRuntime>,
        summarizer: TurnSummarizer,
        dialogue: Vec<PromptDialogueTurn>,
        watermark: TranscriptWatermark,
    },
}

async fn wait_for_focus_tools(
    mut waits: Vec<watch::Receiver<bool>>,
    cancel_rx: &mut watch::Receiver<bool>,
) -> bool {
    for rx in &mut waits {
        loop {
            if *cancel_rx.borrow() {
                return false;
            }
            if *rx.borrow() {
                break;
            }
            tokio::select! {
                _ = cancel_rx.changed() => {
                    if *cancel_rx.borrow() {
                        return false;
                    }
                }
                res = rx.changed() => {
                    if res.is_err() || *rx.borrow() {
                        break;
                    }
                }
            }
        }
    }
    !*cancel_rx.borrow()
}

fn send_cancelled_completion(
    done_tx: &watch::Sender<bool>,
    tx: &mpsc::UnboundedSender<ToolCompletion>,
    call_id: String,
    name: String,
    arguments: Value,
) {
    let _ = done_tx.send(true);
    let _ = tx.send(ToolCompletion {
        call_id,
        name,
        arguments,
        dispatched_message: None,
        output: Value::Null,
        cancelled: true,
        transcript_watermark: None,
        clear_transcript_on_error: false,
    });
}

async fn refine_and_apply_prompt(
    summarizer: &TurnSummarizer,
    mode: PromptRefinementMode,
    dialogue: Vec<PromptDialogueTurn>,
    target_field: &str,
    arguments: &mut Value,
    cancel_rx: &watch::Receiver<bool>,
    call_id: &str,
    tool: &str,
) -> bool {
    let input = PromptRefinementInput { mode, dialogue };
    let refined = summarizer.refine_prompt(&input).await;
    if *cancel_rx.borrow() {
        debug!(
            call_id = %call_id,
            tool = %tool,
            target_field,
            "prompt refinement discarded because tool call was cancelled"
        );
        return false;
    }
    if !refined.trim().is_empty()
        && let Some(obj) = arguments.as_object_mut()
    {
        let before = obj
            .get(target_field)
            .and_then(Value::as_str)
            .map(str::to_string);
        let changed = before.as_deref() != Some(refined.as_str());
        info!(
            call_id = %call_id,
            tool = %tool,
            target_field,
            changed,
            before_chars = before.as_deref().map_or(0, |s| s.chars().count()),
            after_chars = refined.chars().count(),
            "applied refined prompt to tool arguments"
        );
        debug!(
            call_id = %call_id,
            tool = %tool,
            target_field,
            before = before.as_deref().unwrap_or(""),
            after = %refined,
            "refined tool prompt diff"
        );
        obj.insert(target_field.to_string(), Value::String(refined));
    }
    true
}

fn has_non_empty_str_arg(args: &Value, key: &str) -> bool {
    args.get(key)
        .and_then(Value::as_str)
        .is_some_and(|s| !s.trim().is_empty())
}

fn is_dispatch_answering_question(arguments: &Value, runtime: &DaemonRuntime) -> bool {
    if arguments
        .get("mode")
        .and_then(Value::as_str)
        .map(str::trim)
        == Some("interrupt")
    {
        return false;
    }
    if arguments.get("option").is_some_and(|v| !v.is_null())
        || arguments.get("options").is_some_and(|v| !v.is_null())
        || arguments.get("answers").is_some_and(|v| !v.is_null())
    {
        return true;
    }
    let agent_arg = arguments.get("agent").and_then(Value::as_str);
    runtime
        .find_target_agent(agent_arg)
        .is_some_and(|w| w.status == AgentStatus::NeedsInput && w.pending_question.is_some())
}

fn plan_tool_transcript(
    name: &str,
    arguments: &Value,
    runtime: &Arc<DaemonRuntime>,
    transcript_buffer: &TranscriptBuffer,
    defer_focus_check: bool,
) -> ToolTranscriptPlan {
    if !transcript_buffer.has_user_speech() {
        return ToolTranscriptPlan::None;
    }
    match name {
        "dispatch_to_agent" => {
            if defer_focus_check {
                let (dialogue, watermark) = transcript_buffer.snapshot();
                ToolTranscriptPlan::DeferredDispatch {
                    runtime: runtime.clone(),
                    summarizer: runtime.summarizer().clone(),
                    dialogue,
                    watermark,
                }
            } else if is_dispatch_answering_question(arguments, runtime) {
                let (_, watermark) = transcript_buffer.snapshot();
                ToolTranscriptPlan::ClearOnly {
                    watermark,
                    clear_on_error: false,
                }
            } else {
                let (dialogue, watermark) = transcript_buffer.snapshot();
                ToolTranscriptPlan::Refine {
                    mode: PromptRefinementMode::Dispatch,
                    target_field: "message",
                    summarizer: runtime.summarizer().clone(),
                    dialogue,
                    watermark,
                }
            }
        }
        "create_agent" if has_non_empty_str_arg(arguments, "prompt") => {
            let (dialogue, watermark) = transcript_buffer.snapshot();
            ToolTranscriptPlan::Refine {
                mode: PromptRefinementMode::InlineAgentCreate,
                target_field: "prompt",
                summarizer: runtime.summarizer().clone(),
                dialogue,
                watermark,
            }
        }
        "call_skill" => {
            if has_non_empty_str_arg(arguments, "prompt") {
                let skill_name = arguments
                    .get("skill")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("")
                    .to_string();
                let (dialogue, watermark) = transcript_buffer.snapshot();
                ToolTranscriptPlan::Refine {
                    mode: PromptRefinementMode::Skill { skill_name },
                    target_field: "prompt",
                    summarizer: runtime.summarizer().clone(),
                    dialogue,
                    watermark,
                }
            } else {
                let (_, watermark) = transcript_buffer.snapshot();
                ToolTranscriptPlan::ClearOnly {
                    watermark,
                    clear_on_error: false,
                }
            }
        }
        "answer_agent_question" => {
            let (_, watermark) = transcript_buffer.snapshot();
            ToolTranscriptPlan::ClearOnly {
                watermark,
                clear_on_error: false,
            }
        }
        "read_agent_context"
        | "get_agent_diff"
        | "list_agents"
        | "list_projects"
        | "list_models"
        | "cancel_agent"
        | "archive_agent"
        | "reset_agent_branch"
        | "control_agent_cli"
        | "drain_attention_queue" => {
            let (_, watermark) = transcript_buffer.snapshot();
            ToolTranscriptPlan::ClearOnly {
                watermark,
                clear_on_error: true,
            }
        }
        _ => ToolTranscriptPlan::None,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct TranscriptWatermark {
    last_turn_id: u64,
    pending_delta_turn_id: Option<u64>,
    pending_delta_len: usize,
}

#[derive(Debug)]
struct TranscriptBuffer {
    next_turn_id: u64,
    completed_turns: Vec<(u64, PromptDialogueTurn)>,
    pending_user_deltas: String,
    pending_delta_turn_id: Option<u64>,
}

impl Default for TranscriptBuffer {
    fn default() -> Self {
        Self {
            next_turn_id: 1,
            completed_turns: Vec::new(),
            pending_user_deltas: String::new(),
            pending_delta_turn_id: None,
        }
    }
}

impl TranscriptBuffer {
    fn alloc_turn_id(&mut self) -> u64 {
        let id = self.next_turn_id;
        self.next_turn_id = self.next_turn_id.saturating_add(1);
        id
    }

    fn has_user_speech(&self) -> bool {
        self.completed_turns
            .iter()
            .any(|(_, turn)| turn.role == PromptDialogueRole::User)
            || !self.pending_user_deltas.trim().is_empty()
    }

    fn push_user_delta(&mut self, delta: &str) {
        self.pending_user_deltas.push_str(delta);
        if self.pending_delta_turn_id.is_none() && !self.pending_user_deltas.trim().is_empty() {
            self.pending_delta_turn_id = Some(self.alloc_turn_id());
        }
    }

    fn complete_user_turn(&mut self, transcript: &str) {
        self.pending_user_deltas.clear();
        let pending_id = self.pending_delta_turn_id.take();
        if !transcript.trim().is_empty() {
            let id = pending_id.unwrap_or_else(|| self.alloc_turn_id());
            self.completed_turns.push((
                id,
                PromptDialogueTurn {
                    role: PromptDialogueRole::User,
                    text: transcript.to_string(),
                },
            ));
        }
    }

    fn complete_assistant_turn(&mut self, transcript: &str) {
        if !transcript.trim().is_empty() && self.has_user_speech() {
            let id = self.alloc_turn_id();
            self.completed_turns.push((
                id,
                PromptDialogueTurn {
                    role: PromptDialogueRole::Orchestrator,
                    text: transcript.to_string(),
                },
            ));
        }
    }

    fn snapshot(&self) -> (Vec<PromptDialogueTurn>, TranscriptWatermark) {
        let mut turns = Vec::with_capacity(self.completed_turns.len() + 1);
        let mut last_turn_id = 0u64;
        for (id, turn) in &self.completed_turns {
            last_turn_id = last_turn_id.max(*id);
            turns.push(turn.clone());
        }
        let (pending_delta_turn_id, pending_delta_len) =
            if !self.pending_user_deltas.trim().is_empty() {
                if let Some(pid) = self.pending_delta_turn_id {
                    last_turn_id = last_turn_id.max(pid);
                }
                turns.push(PromptDialogueTurn {
                    role: PromptDialogueRole::User,
                    text: self.pending_user_deltas.trim().to_string(),
                });
                (self.pending_delta_turn_id, self.pending_user_deltas.len())
            } else {
                (None, 0)
            };
        (
            turns,
            TranscriptWatermark {
                last_turn_id,
                pending_delta_turn_id,
                pending_delta_len,
            },
        )
    }

    fn clear_up_to(&mut self, wm: TranscriptWatermark) {
        self.completed_turns.retain(|(id, _)| *id > wm.last_turn_id);
        if wm.pending_delta_turn_id.is_some()
            && self.pending_delta_turn_id == wm.pending_delta_turn_id
        {
            if self.pending_user_deltas.len() <= wm.pending_delta_len {
                self.pending_user_deltas.clear();
                self.pending_delta_turn_id = None;
            } else if self.pending_user_deltas.is_char_boundary(wm.pending_delta_len) {
                let remaining = self.pending_user_deltas[wm.pending_delta_len..]
                    .trim_start()
                    .to_string();
                if remaining.is_empty() {
                    self.pending_user_deltas.clear();
                    self.pending_delta_turn_id = None;
                } else {
                    self.pending_user_deltas = remaining;
                    self.pending_delta_turn_id = Some(self.alloc_turn_id());
                }
            }
        }
        if let Some(first_user_idx) = self
            .completed_turns
            .iter()
            .position(|(_, turn)| turn.role == PromptDialogueRole::User)
        {
            self.completed_turns.drain(..first_user_idx);
        } else {
            self.completed_turns.clear();
        }
    }

    fn clear(&mut self) {
        self.completed_turns.clear();
        self.pending_user_deltas.clear();
        self.pending_delta_turn_id = None;
    }
}

struct AgentRef {
    id: String,
    name: String,
}

/// Scans streaming assistant transcript deltas across chunk boundaries for
/// active (non-`Archived`) Agent names using case-insensitive word-boundary matching,
/// deduplicating consecutive mentions of the same Agent.
#[derive(Debug, Default)]
struct VisualFocusFollower {
    rolling: String,
    prev_was_word_char: bool,
    last_agent_id: Option<String>,
}

impl VisualFocusFollower {
    fn is_word_char(c: char) -> bool {
        c.is_alphanumeric() || c == '_'
    }

    fn push_delta(&mut self, delta: &str, active_agents: &[AgentRef]) -> Vec<String> {
        self.rolling.push_str(delta);
        self.scan(active_agents, false)
    }

    fn flush(&mut self, active_agents: &[AgentRef]) -> Vec<String> {
        let matched = self.scan(active_agents, true);
        self.reset();
        matched
    }

    fn reset(&mut self) {
        self.rolling.clear();
        self.prev_was_word_char = false;
        self.last_agent_id = None;
    }

    fn scan(&mut self, active_agents: &[AgentRef], flush: bool) -> Vec<String> {
        if self.rolling.is_empty() {
            return Vec::new();
        }

        let mut candidates: Vec<(&str, Vec<char>)> = active_agents
            .iter()
            .filter_map(|agent| {
                let trimmed = agent.name.trim();
                if trimmed.is_empty() {
                    return None;
                }
                let chars: Vec<char> = trimmed.to_lowercase().chars().collect();
                if chars.is_empty() {
                    None
                } else {
                    Some((agent.id.as_str(), chars))
                }
            })
            .collect();
        if candidates.is_empty() {
            if flush {
                self.rolling.clear();
                self.prev_was_word_char = false;
            }
            return Vec::new();
        }
        // Longest name first so e.g. "alpha-api" beats "alpha" at the same offset.
        candidates.sort_by(|a, b| b.1.len().cmp(&a.1.len()));
        let max_pat_chars = candidates[0].1.len();

        let mut lower: Vec<(char, usize, usize)> = Vec::with_capacity(self.rolling.len());
        for (orig_start, c) in self.rolling.char_indices() {
            let orig_end = orig_start + c.len_utf8();
            for lc in c.to_lowercase() {
                lower.push((lc, orig_start, orig_end));
            }
        }

        let mut emitted = Vec::new();
        let mut consumed_byte = 0usize;
        let mut i = 0usize;
        let mut pending_end_match_start: Option<usize> = None;

        while i < lower.len() {
            let start_ok = if i == 0 {
                !self.prev_was_word_char
            } else {
                !Self::is_word_char(lower[i - 1].0)
            };

            if start_ok {
                let mut matched_len = None;
                let mut matched_id = None;
                for (id, pat) in &candidates {
                    let plen = pat.len();
                    if i + plen <= lower.len()
                        && pat
                            .iter()
                            .enumerate()
                            .all(|(k, &pc)| lower[i + k].0 == pc)
                    {
                        if i + plen < lower.len() {
                            if !Self::is_word_char(lower[i + plen].0) {
                                matched_len = Some(plen);
                                matched_id = Some(*id);
                                break;
                            }
                        } else if flush {
                            matched_len = Some(plen);
                            matched_id = Some(*id);
                            break;
                        } else {
                            // Touching end of current delta without trailing delimiter;
                            // retain from here until more text or completion arrives.
                            pending_end_match_start = Some(lower[i].1);
                            break;
                        }
                    }
                }

                if let (Some(plen), Some(id)) = (matched_len, matched_id) {
                    if self.last_agent_id.as_deref() != Some(id) {
                        self.last_agent_id = Some(id.to_string());
                        emitted.push(id.to_string());
                    }
                    consumed_byte = lower[i + plen - 1].2;
                    i += plen;
                    continue;
                }
                if pending_end_match_start.is_some() {
                    break;
                }
            }
            i += 1;
        }

        if flush {
            self.rolling.clear();
            self.prev_was_word_char = false;
            return emitted;
        }

        let mut trim_to = consumed_byte;
        if let Some(pending_start) = pending_end_match_start {
            trim_to = trim_to.max(pending_start);
        } else if self.rolling.len().saturating_sub(trim_to) > max_pat_chars.saturating_mul(4) + 64
        {
            // Bound rolling buffer while keeping enough suffix for any cross-chunk Agent name.
            let keep_min = max_pat_chars.saturating_mul(4) + 8;
            let raw_target = self.rolling.len().saturating_sub(keep_min);
            if raw_target > trim_to {
                let safe_target = self
                    .rolling
                    .char_indices()
                    .map(|(idx, _)| idx)
                    .find(|&idx| idx >= raw_target)
                    .unwrap_or(self.rolling.len());
                trim_to = safe_target;
            }
        }

        if trim_to > 0 {
            if let Some(last_trimmed) = self.rolling[..trim_to].chars().next_back() {
                self.prev_was_word_char = Self::is_word_char(last_trimmed);
            }
            self.rolling.drain(..trim_to);
        }

        emitted
    }
}

struct PendingVisualSwitch {
    due_at: tokio::time::Instant,
    agent_id: String,
}

async fn sleep_until_next_visual_switch(queue: &VecDeque<PendingVisualSwitch>) {
    if let Some(front) = queue.front() {
        tokio::time::sleep_until(front.due_at).await;
    } else {
        std::future::pending::<()>().await;
    }
}

/// Consolidated Orchestrator agent loop composing `DaemonRuntime`, `ToolRegistry`,
/// `RealtimeModel` adapters, `PromptProfile`, and `AudioIo`.
pub struct OrchestratorHarness {
    runtime: Arc<DaemonRuntime>,
    registry: Arc<ToolRegistry>,
    models: HashMap<VoiceProvider, Arc<dyn RealtimeModel>>,
    profile: Arc<dyn PromptProfile>,
    config: HarnessConfig,
    gates: Arc<AudioGates>,
    playback_ring: Arc<PlaybackRingBuffer>,
    speech_detector: LocalSpeechDetector,
    event_tx: broadcast::Sender<HarnessEvent>,
    provider: VoiceProvider,
    session: Option<Box<dyn RealtimeSession>>,
    activity: IdleActivityTracker,
    standby: StandbyQueues,
    started_at: Instant,
    last_activity_ms: u64,
    has_ever_connected: bool,
    last_voice_enabled: bool,
    last_runtime_provider: VoiceProvider,
    last_ptt: bool,
    pending_tools_sync: bool,
    last_synced_tools: Vec<ToolSpec>,
    pending_instructions_sync: bool,
    last_synced_instructions: String,
    session_resumed: bool,
    compacting: Arc<AtomicBool>,
    in_flight_tools: HashMap<String, InFlightTool>,
    awaiting_tool_response_since: Option<Instant>,
    last_dispatch: Option<RecentDispatch>,
    transcript_buffer: TranscriptBuffer,
    visual_focus_follower: VisualFocusFollower,
    pending_visual_switches: VecDeque<PendingVisualSwitch>,
}

impl OrchestratorHarness {
    pub fn new(
        runtime: Arc<DaemonRuntime>,
        registry: Arc<ToolRegistry>,
        models: HashMap<VoiceProvider, Arc<dyn RealtimeModel>>,
        profile: Arc<dyn PromptProfile>,
        config: HarnessConfig,
    ) -> Self {
        let initial_status = runtime.status();
        let gates = Arc::new(AudioGates::new(initial_status.muted));
        gates.set_ptt_active(initial_status.ptt_active);
        let playback_ring = Arc::new(PlaybackRingBuffer::new(AUDIO_RING_CAPACITY));
        let (event_tx, _) = broadcast::channel(HARNESS_EVENT_CAPACITY);
        let provider = config.initial_provider;

        Self {
            runtime,
            registry,
            models,
            profile,
            config,
            gates,
            playback_ring,
            speech_detector: LocalSpeechDetector::default(),
            event_tx,
            provider,
            session: None,
            activity: IdleActivityTracker::default(),
            standby: StandbyQueues::default(),
            started_at: Instant::now(),
            last_activity_ms: 0,
            has_ever_connected: false,
            last_voice_enabled: initial_status.voice_enabled,
            last_runtime_provider: initial_status.provider,
            last_ptt: initial_status.ptt_active,
            pending_tools_sync: false,
            last_synced_tools: Vec::new(),
            pending_instructions_sync: false,
            last_synced_instructions: String::new(),
            session_resumed: false,
            compacting: Arc::new(AtomicBool::new(false)),
            in_flight_tools: HashMap::new(),
            awaiting_tool_response_since: None,
            last_dispatch: None,
            transcript_buffer: TranscriptBuffer::default(),
            visual_focus_follower: VisualFocusFollower::default(),
            pending_visual_switches: VecDeque::new(),
        }
    }

    pub fn with_speech_detector(mut self, detector: LocalSpeechDetector) -> Self {
        self.speech_detector = detector;
        self
    }

    pub fn gates(&self) -> &Arc<AudioGates> {
        &self.gates
    }

    pub fn playback_ring(&self) -> &Arc<PlaybackRingBuffer> {
        &self.playback_ring
    }

    pub fn subscribe_events(&self) -> broadcast::Receiver<HarnessEvent> {
        self.event_tx.subscribe()
    }

    pub fn spawn(self) -> OrchestratorHarnessHandle {
        let (audio_io, aec_enabled) = if self.config.enable_audio_io {
            let (io, hw_ok) = open_default_audio_or_null();
            if !hw_ok {
                info!("audio hardware unavailable; continuing with NullAudioIo fallback");
            }
            (Some(io), hw_ok)
        } else {
            (None, false)
        };
        self.spawn_with_audio(audio_io, aec_enabled)
    }

    pub fn spawn_with_audio(
        mut self,
        audio_io: Option<Box<dyn AudioIo>>,
        aec_enabled: bool,
    ) -> OrchestratorHarnessHandle {
        self.runtime.set_aec_enabled(aec_enabled);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let task = tokio::spawn(async move {
            self.run_loop(audio_io, shutdown_rx).await;
        });
        OrchestratorHarnessHandle {
            shutdown_tx: Some(shutdown_tx),
            task: Some(task),
        }
    }

    fn now_ms(&self) -> u64 {
        self.started_at.elapsed().as_millis() as u64
    }

    fn mark_active(&mut self) {
        self.last_activity_ms = self.now_ms();
    }

    fn active_model(&self) -> Option<Arc<dyn RealtimeModel>> {
        self.models.get(&self.provider).cloned()
    }

    fn has_active_api_key(&self) -> bool {
        self.models
            .get(&self.provider)
            .is_some_and(|m| m.has_api_key())
    }

    fn sync_playback_ends_at(&mut self, now_ms: u64) {
        let buffered_ms = self.playback_ring.buffered_ms();
        if buffered_ms > 0 {
            let ring_end = now_ms.saturating_add(buffered_ms);
            self.activity.playback_ends_at_ms = self.activity.playback_ends_at_ms.max(ring_end);
        } else if !self.activity.output_audio_playing && self.activity.playback_ends_at_ms <= now_ms
        {
            self.activity.playback_ends_at_ms = 0;
        }
    }

    fn is_awaiting_tool_response(&mut self) -> bool {
        let Some(since) = self.awaiting_tool_response_since else {
            return false;
        };
        if since.elapsed() >= AWAITING_TOOL_RESPONSE_TIMEOUT {
            self.awaiting_tool_response_since = None;
            false
        } else {
            true
        }
    }

    fn is_voice_idle(&mut self) -> bool {
        let now = self.now_ms();
        self.sync_playback_ends_at(now);
        !self.activity.user_speaking
            && !self.activity.assistant_responding
            && !self.activity.output_audio_playing
            && self.in_flight_tools.is_empty()
            && !self.is_awaiting_tool_response()
            && self.activity.playback_ends_at_ms <= now
    }

    fn match_duplicate_dispatch(&mut self, arguments: &Value) -> Option<(String, Value)> {
        if self.transcript_buffer.has_user_speech() || has_structured_question_args(arguments) {
            return None;
        }
        let raw_message = arguments.get("message").and_then(Value::as_str)?;
        let norm = normalize_dispatch_message(raw_message);
        if norm.is_empty() {
            return None;
        }
        let recent = self.last_dispatch.as_ref()?;
        if recent.recorded_at.elapsed() > DISPATCH_DEDUP_WINDOW {
            self.last_dispatch = None;
            return None;
        }
        let mode = dispatch_mode_str(arguments);
        if mode != recent.mode {
            return None;
        }
        let agent_arg = arguments.get("agent").and_then(Value::as_str);
        let resolved_id = self.runtime.find_target_agent(agent_arg).map(|a| a.id);
        if resolved_id.as_deref() != Some(recent.agent_id.as_str()) {
            return None;
        }
        if norm != recent.raw_message_norm && norm != recent.dispatched_message_norm {
            return None;
        }
        let mut output = recent.output.clone();
        if let Some(obj) = output.as_object_mut() {
            obj.insert("already_dispatched".to_string(), Value::Bool(true));
        }
        Some((recent.agent_id.clone(), output))
    }

    fn sync_voice_state_to_runtime(&self) {
        let next = if !self.last_voice_enabled {
            VoiceState::Off
        } else if self.session.is_none() {
            VoiceState::Standby
        } else if self.activity.assistant_responding || self.activity.output_audio_playing {
            VoiceState::Speaking
        } else {
            VoiceState::Listening
        };
        self.runtime.set_voice_state(next);
    }

    fn emit_event(&self, event: HarnessEvent) {
        let _ = self.event_tx.send(event);
    }

    /// Refreshes provider endpoint configs, API keys, and idle sleep timeout from the
    /// runtime's SQLite `Store` without disrupting an active session.
    pub fn refresh_voice_config_from_store(&mut self) -> bool {
        let Ok(entries) = self.runtime.store().load_settings_entries() else {
            return false;
        };
        if entries.is_empty() {
            return false;
        }
        if let Some(raw) = entries
            .get("voice_idle_sleep_ms")
            .and_then(|v| v.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            && let Ok(ms) = raw.parse::<u64>()
        {
            self.config.idle_sleep_ms = ms;
        }
        for model in self.models.values() {
            model.apply_settings_entries(&entries);
        }
        self.runtime.summarizer().apply_settings_entries(&entries);
        true
    }

    async fn connect_session(&mut self, resumed: bool) -> Result<(), String> {
        self.refresh_voice_config_from_store();
        let model = self
            .active_model()
            .ok_or_else(|| format!("no RealtimeModel configured for {}", self.provider.as_str()))?;
        let cfg = build_session_config(
            &*self.profile,
            self.runtime.store(),
            self.registry.active_specs(),
            resumed,
        );
        let session = model
            .connect(&cfg, resumed)
            .await
            .map_err(|err| err.to_string())?;
        self.last_synced_tools = cfg.tools;
        self.last_synced_instructions = cfg.instructions;
        self.pending_tools_sync = false;
        self.pending_instructions_sync = false;
        self.awaiting_tool_response_since = None;
        self.session_resumed = resumed;
        self.session = Some(session);
        self.has_ever_connected = true;
        self.mark_active();
        self.sync_voice_state_to_runtime();
        self.emit_event(HarnessEvent::Connected {
            provider: self.provider,
            resumed,
        });
        Ok(())
    }

    async fn wake(&mut self, _reason: WakeReason) {
        if self.session.is_some() {
            return;
        }
        self.refresh_voice_config_from_store();
        let resumed = self.has_ever_connected
            || !self
                .runtime
                .store()
                .list_orchestrator_messages(1)
                .unwrap_or_default()
                .is_empty();
        if let Err(err) = self.connect_session(resumed).await {
            warn!(%err, provider = self.provider.as_str(), "failed to wake RealtimeSession");
            self.runtime.set_voice_state(VoiceState::Error);
            return;
        }
        self.flush_standby_queues(resumed).await;
    }

    async fn flush_standby_queues(&mut self, _resumed: bool) {
        self.standby.seed_wake_audio_from_pre_roll();
        let wake_audio = self.standby.wake_audio.drain_all();
        // Pull-based loop: never replay synthetic silent context syncs or turn boundary prompts
        // on wake. `build_session_config` already reads live runtime state from SQLite.
        self.standby.pending_silent_syncs.clear();
        self.standby.pending_turn_boundary_prompt = None;
        let text_msgs: Vec<String> = self.standby.pending_text_messages.drain(..).collect();

        if let Some(session) = self.session.as_mut() {
            for chunk in wake_audio {
                if let Err(err) = session.send_audio_pcm16(&chunk).await {
                    debug!(%err, "failed to flush pre-roll wake audio");
                    break;
                }
            }
            for text in text_msgs {
                if let Err(err) = session.send_user_text_and_respond(&text).await {
                    debug!(%err, "failed to flush pending user text");
                }
            }
        }
    }

    fn cancel_pending_visual_switches(&mut self) {
        self.pending_visual_switches.clear();
        self.visual_focus_follower.reset();
    }

    fn active_agents_for_visual_focus(&self) -> Vec<AgentRef> {
        self.runtime
            .store()
            .list_agents(false)
            .unwrap_or_default()
            .into_iter()
            .filter(|a| a.status != AgentStatus::Archived)
            .map(|a| AgentRef {
                id: a.id,
                name: a.name,
            })
            .collect()
    }

    async fn schedule_visual_switches(&mut self, agent_ids: Vec<String>) {
        if agent_ids.is_empty() {
            return;
        }
        let now_ms = self.now_ms();
        self.sync_playback_ends_at(now_ms);
        let delay_ms = self.activity.playback_ends_at_ms.saturating_sub(now_ms);
        let base_due = tokio::time::Instant::now() + Duration::from_millis(delay_ms);
        for agent_id in agent_ids {
            let due_at = self
                .pending_visual_switches
                .back()
                .map_or(base_due, |prev| prev.due_at.max(base_due));
            self.pending_visual_switches
                .push_back(PendingVisualSwitch { due_at, agent_id });
        }
        self.flush_due_visual_switches().await;
    }

    async fn flush_due_visual_switches(&mut self) {
        let now = tokio::time::Instant::now();
        while self
            .pending_visual_switches
            .front()
            .is_some_and(|item| item.due_at <= now)
        {
            if let Some(item) = self.pending_visual_switches.pop_front()
                && let Err(err) = self.runtime.present_agent_visual(&item.agent_id).await
            {
                debug!(
                    agent_id = %item.agent_id,
                    %err,
                    "visual-only agent presentation failed"
                );
            }
        }
    }

    async fn sleep(&mut self) {
        self.playback_ring.flush();
        self.cancel_all_in_flight_tools();
        self.cancel_pending_visual_switches();
        if let Some(mut session) = self.session.take() {
            let _ = session.close().await;
        }
        self.activity.reset();
        self.pending_tools_sync = false;
        self.pending_instructions_sync = false;
        self.last_synced_instructions.clear();
        self.session_resumed = false;
        self.standby.clear_audio();
        self.awaiting_tool_response_since = None;
        self.last_dispatch = None;
        self.transcript_buffer.clear();
        self.runtime.clear_all_streaming_messages();
        self.spawn_history_compaction();
        self.emit_event(HarnessEvent::Slept {
            provider: self.provider,
        });
        self.sync_voice_state_to_runtime();
    }

    fn spawn_history_compaction(&self) {
        if self
            .compacting
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .is_err()
        {
            return;
        }
        let store = self.runtime.store().clone();
        let summarizer = self.runtime.summarizer().clone();
        let flag = self.compacting.clone();
        tokio::spawn(async move {
            match compact_orchestrator_history(&store, &summarizer).await {
                Ok(true) => debug!("compacted orchestrator conversation history on sleep"),
                Ok(false) => {}
                Err(err) => warn!(%err, "failed to compact orchestrator conversation history"),
            }
            flag.store(false, Ordering::Release);
        });
    }

    fn cancel_all_in_flight_tools(&mut self) {
        for (_, mut entry) in self.in_flight_tools.drain() {
            entry.cancelled = true;
            let _ = entry.cancel_tx.send(true);
        }
        self.activity.in_flight_tool_calls = 0;
    }

    async fn maybe_sleep_if_idle(&mut self) -> bool {
        if self.session.is_none() || self.config.idle_sleep_ms == 0 {
            return false;
        }
        let now = self.now_ms();
        self.sync_playback_ends_at(now);
        self.activity.in_flight_tool_calls = self.in_flight_tools.len();
        if self.activity.is_busy(now) {
            self.mark_active();
            return false;
        }
        if now.saturating_sub(self.last_activity_ms) >= self.config.idle_sleep_ms {
            self.sleep().await;
            return true;
        }
        false
    }

    async fn maybe_flush_pending_instructions_sync(&mut self) {
        if !self.pending_instructions_sync || self.session.is_none() || !self.is_voice_idle() {
            return;
        }
        self.pending_instructions_sync = false;
        let tools = self.registry.active_specs();
        let cfg = build_session_config(
            &*self.profile,
            self.runtime.store(),
            tools.clone(),
            self.session_resumed,
        );
        if cfg.instructions == self.last_synced_instructions {
            return;
        }
        let active_tools = cfg.tools.len();
        let supports_in_place = self
            .session
            .as_ref()
            .is_some_and(|s| s.update_support().supports_in_place());

        if supports_in_place {
            if let Some(session) = self.session.as_mut() {
                match session.update_session(&cfg).await {
                    Ok(()) => {
                        self.last_synced_instructions = cfg.instructions;
                        self.last_synced_tools = cfg.tools;
                        self.emit_event(HarnessEvent::SessionUpdated {
                            provider: self.provider,
                            reconnected: false,
                            active_tools,
                        });
                        return;
                    }
                    Err(VoiceError::UnsupportedSessionUpdate(_)) => {
                        debug!("provider requires reconnect for silent instruction refresh");
                    }
                    Err(err) => {
                        warn!(%err, "failed to apply silent in-place instruction refresh");
                        return;
                    }
                }
            } else {
                return;
            }
        }

        self.refresh_voice_config_from_store();
        let reconnect_cfg = build_session_config(&*self.profile, self.runtime.store(), tools, true);
        self.cancel_all_in_flight_tools();
        if let Some(mut old) = self.session.take() {
            let _ = old.close().await;
        }
        if let Some(model) = self.active_model() {
            match model.connect(&reconnect_cfg, true).await {
                Ok(new_session) => {
                    self.last_synced_instructions = reconnect_cfg.instructions;
                    self.last_synced_tools = reconnect_cfg.tools;
                    self.session_resumed = true;
                    self.session = Some(new_session);
                    self.mark_active();
                    self.emit_event(HarnessEvent::SessionUpdated {
                        provider: self.provider,
                        reconnected: true,
                        active_tools,
                    });
                }
                Err(err) => {
                    warn!(%err, "failed to reconnect session for silent instruction refresh");
                    self.runtime.set_voice_state(VoiceState::Error);
                }
            }
        }
    }

    async fn maybe_flush_pending_tools_sync(&mut self) {
        if !self.pending_tools_sync || self.session.is_none() || !self.is_voice_idle() {
            return;
        }
        self.pending_tools_sync = false;
        let tools = self.registry.active_specs();
        if tools == self.last_synced_tools {
            return;
        }
        let active_tools = tools.len();
        let supports_in_place = self
            .session
            .as_ref()
            .is_some_and(|s| s.update_support().supports_in_place());

        if supports_in_place {
            if let Some(session) = self.session.as_mut() {
                match session.update_tools(&tools).await {
                    Ok(()) => {
                        self.last_synced_tools = tools;
                        self.emit_event(HarnessEvent::SessionUpdated {
                            provider: self.provider,
                            reconnected: false,
                            active_tools,
                        });
                        return;
                    }
                    Err(VoiceError::UnsupportedSessionUpdate(_)) => {
                        debug!("provider requires reconnect for current tool update");
                    }
                    Err(err) => {
                        warn!(%err, "failed to apply in-place tool registry update");
                        return;
                    }
                }
            } else {
                return;
            }
        }

        self.refresh_voice_config_from_store();
        let cfg = build_session_config(&*self.profile, self.runtime.store(), tools.clone(), true);
        self.cancel_all_in_flight_tools();
        if let Some(mut old) = self.session.take() {
            let _ = old.close().await;
        }
        if let Some(model) = self.active_model() {
            match model.connect(&cfg, true).await {
                Ok(new_session) => {
                    self.last_synced_tools = tools;
                    self.last_synced_instructions = cfg.instructions;
                    self.pending_instructions_sync = false;
                    self.session_resumed = true;
                    self.session = Some(new_session);
                    self.mark_active();
                    self.emit_event(HarnessEvent::SessionUpdated {
                        provider: self.provider,
                        reconnected: true,
                        active_tools,
                    });
                }
                Err(err) => {
                    warn!(%err, "failed to reconnect session after tool registry change");
                    self.runtime.set_voice_state(VoiceState::Error);
                }
            }
        }
    }

    fn persist_message(
        &self,
        role: OrchestratorRole,
        text: &str,
        tool_name: Option<String>,
        tool_ok: Option<bool>,
    ) {
        let now = Utc::now().to_rfc3339();
        let msg = OrchestratorMessage {
            id: Uuid::new_v4().to_string(),
            role,
            text: text.to_string(),
            tool_name,
            tool_ok,
            provider: Some(self.provider),
            created_at: now.clone(),
            updated_at: now,
        };
        if let Err(err) = self.runtime.record_orchestrator_message(&msg) {
            warn!(%err, "failed to persist orchestrator message");
        }
    }

    async fn sync_from_runtime(&mut self) {
        self.refresh_voice_config_from_store();
        let st = self.runtime.status();
        self.gates.set_muted(st.muted);
        self.gates.set_ptt_active(st.ptt_active);

        if st.voice_enabled != self.last_voice_enabled {
            self.last_voice_enabled = st.voice_enabled;
            if !st.voice_enabled {
                self.speech_detector.reset();
                self.sleep().await;
            } else {
                self.refresh_voice_config_from_store();
                if self.has_active_api_key() && self.session.is_none() {
                    self.wake(WakeReason::Manual).await;
                } else {
                    self.sync_voice_state_to_runtime();
                }
            }
        }

        if st.provider != self.last_runtime_provider {
            self.last_runtime_provider = st.provider;
            let next = st.provider;
            self.provider = next;
            self.awaiting_tool_response_since = None;
            self.last_dispatch = None;
            self.transcript_buffer.clear();
            self.runtime.clear_all_streaming_messages();
            let was_connected = self.session.is_some();
            if was_connected {
                if let Some(mut old) = self.session.take() {
                    let _ = old.close().await;
                }
                self.refresh_voice_config_from_store();
                if self.has_active_api_key() {
                    let _ = self.connect_session(true).await;
                } else {
                    self.sync_voice_state_to_runtime();
                }
            }
        }

        let ptt_rising = st.ptt_active && !self.last_ptt;
        self.last_ptt = st.ptt_active;
        if ptt_rising && self.last_voice_enabled && self.session.is_none() {
            self.refresh_voice_config_from_store();
            if self.has_active_api_key() {
                self.wake(WakeReason::Ptt).await;
            }
        }

        if self.session.is_some() {
            self.pending_instructions_sync = true;
            self.maybe_flush_pending_instructions_sync().await;
        }
    }

    async fn run_loop(
        &mut self,
        audio_io: Option<Box<dyn AudioIo>>,
        mut shutdown_rx: watch::Receiver<bool>,
    ) {
        let mut rev_rx = self.runtime.subscribe();
        let mut reg_rx = self.registry.subscribe();
        let mut event_rx = self.runtime.subscribe_events();
        let mut idle_tick = tokio::time::interval(self.config.idle_check_interval);

        let (mic_tx, mut mic_rx) = mpsc::channel::<Vec<u8>>(64);
        let (spk_tx, spk_rx) = mpsc::unbounded_channel::<Vec<u8>>();
        let (tool_done_tx, mut tool_done_rx) = mpsc::unbounded_channel::<ToolCompletion>();
        let (progress_tx, mut progress_rx) = mpsc::channel::<ToolProgressEvent>(TOOL_PROGRESS_CAPACITY);

        let audio_shutdown = shutdown_rx.clone();
        let audio_task = if let Some(io) = audio_io {
            let gates = self.gates.clone();
            let ring = self.playback_ring.clone();
            Some(tokio::task::spawn_blocking(move || {
                run_audio_thread(io, gates, ring, mic_tx, spk_rx, audio_shutdown);
            }))
        } else {
            drop(mic_tx);
            drop(spk_rx);
            None
        };

        self.sync_from_runtime().await;
        if self.config.auto_connect && self.last_voice_enabled && self.has_active_api_key()
            && let Err(err) = self.connect_session(false).await
        {
            warn!(%err, "failed initial RealtimeSession connect; staying in standby");
            self.runtime.set_voice_state(VoiceState::Error);
        }

        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        break;
                    }
                }
                res = rev_rx.changed() => {
                    if res.is_err() {
                        break;
                    }
                    let _ = rev_rx.borrow_and_update();
                    self.sync_from_runtime().await;
                }
                res = reg_rx.changed() => {
                    if res.is_ok() {
                        let _ = reg_rx.borrow_and_update();
                        self.pending_tools_sync = true;
                        self.maybe_flush_pending_tools_sync().await;
                    }
                }
                ev = event_rx.recv() => {
                    match ev {
                        Ok(RuntimeEvent::SilentContextSync { agent_name, .. }) => {
                            if self.session.is_some() {
                                debug!(
                                    agent = %agent_name,
                                    "silent context sync recorded; scheduling silent idle instruction refresh"
                                );
                                self.pending_instructions_sync = true;
                                self.maybe_flush_pending_instructions_sync().await;
                            }
                        }
                        Ok(RuntimeEvent::AttentionEnqueued { item }) => {
                            if self.session.is_some() {
                                debug!(
                                    agent = %item.agent_name,
                                    reason = item.reason.as_str(),
                                    "attention enqueued; scheduling silent idle instruction refresh"
                                );
                                self.pending_instructions_sync = true;
                                self.maybe_flush_pending_instructions_sync().await;
                            } else {
                                debug!(
                                    agent = %item.agent_name,
                                    reason = item.reason.as_str(),
                                    "attention enqueued while in standby; not waking"
                                );
                            }
                        }
                        Ok(RuntimeEvent::TurnBoundary { .. }) => {}
                        Err(broadcast::error::RecvError::Lagged(n)) => {
                            warn!(skipped = n, "harness runtime event channel lagged");
                        }
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
                Some(progress) = progress_rx.recv() => {
                    self.emit_event(HarnessEvent::ToolProgress(progress));
                }
                Some(done) = tool_done_rx.recv() => {
                    self.handle_tool_completion(done).await;
                }
                Some(pcm16) = mic_rx.recv() => {
                    self.handle_mic_frame(pcm16).await;
                }
                _ = sleep_until_next_visual_switch(&self.pending_visual_switches), if !self.pending_visual_switches.is_empty() => {
                    self.flush_due_visual_switches().await;
                }
                _ = idle_tick.tick() => {
                    self.maybe_flush_pending_tools_sync().await;
                    self.maybe_flush_pending_instructions_sync().await;
                    let _ = self.maybe_sleep_if_idle().await;
                }
                ev_res = next_session_event(&mut self.session), if self.session.is_some() => {
                    match ev_res {
                        Ok(Some(ev)) => {
                            self.handle_model_event(ev, &spk_tx, &tool_done_tx, &progress_tx).await;
                        }
                        Ok(None) => {
                            self.session = None;
                            self.cancel_pending_visual_switches();
                            self.transcript_buffer.clear();
                            self.runtime.clear_all_streaming_messages();
                            self.sync_voice_state_to_runtime();
                        }
                        Err(err) => {
                            warn!(%err, "RealtimeSession error");
                            self.sleep().await;
                            self.runtime.set_voice_state(VoiceState::Error);
                        }
                    }
                }
            }
        }

        self.sleep().await;
        self.runtime.set_voice_state(VoiceState::Off);
        if let Some(handle) = audio_task {
            let _ = handle.await;
        }
    }

    async fn handle_mic_frame(&mut self, pcm16: Vec<u8>) {
        if !self.last_voice_enabled || !self.gates.should_transmit_mic() {
            self.speech_detector.reset();
            return;
        }

        let samples = pcm16_le_to_f32(&pcm16);
        let rms = compute_rms(&samples);

        if self.session.is_some() {
            if rms >= self.speech_detector.current_threshold() {
                self.mark_active();
            }
            if let Some(session) = self.session.as_mut()
                && let Err(err) = session.send_audio_pcm16(&pcm16).await
            {
                debug!(%err, "failed to send mic audio chunk");
            }
        } else {
            self.standby.pre_roll.push(pcm16);
            if !self.gates.is_muted()
                && self.has_active_api_key()
                && self.speech_detector.push_frame(&samples)
            {
                info!(
                    rms,
                    noise_floor = self.speech_detector.noise_floor(),
                    "local speech detected; waking orchestrator harness"
                );
                self.speech_detector.reset();
                self.wake(WakeReason::UnmuteSpeech).await;
            }
        }
    }

    async fn handle_tool_completion(&mut self, done: ToolCompletion) {
        let was_cancelled = self
            .in_flight_tools
            .remove(&done.call_id)
            .is_some_and(|e| e.cancelled)
            || done.cancelled;
        self.activity.in_flight_tool_calls = self.in_flight_tools.len();
        self.mark_active();

        if was_cancelled {
            if done.name == "dispatch_to_agent" {
                self.last_dispatch = None;
            }
            self.emit_event(HarnessEvent::ToolCancelled {
                call_id: done.call_id,
                name: done.name,
            });
            return;
        }

        let (ok, log_text) = format_tool_log(&done.name, &done.arguments, &done.output);
        if done.name == "dispatch_to_agent" {
            if ok
                && !has_structured_question_args(&done.arguments)
                && let Some(raw_msg) = done.arguments.get("message").and_then(Value::as_str)
                && let Some(agent_id) = done.output.pointer("/agent/id").and_then(Value::as_str)
            {
                let raw_message_norm = normalize_dispatch_message(raw_msg);
                let dispatched_message_norm = done
                    .dispatched_message
                    .as_deref()
                    .map(normalize_dispatch_message)
                    .unwrap_or_else(|| raw_message_norm.clone());
                if !raw_message_norm.is_empty() || !dispatched_message_norm.is_empty() {
                    self.last_dispatch = Some(RecentDispatch {
                        agent_id: agent_id.to_string(),
                        mode: dispatch_mode_str(&done.arguments).to_string(),
                        raw_message_norm,
                        dispatched_message_norm,
                        output: done.output.clone(),
                        recorded_at: Instant::now(),
                    });
                } else {
                    self.last_dispatch = None;
                }
            } else {
                self.last_dispatch = None;
            }
        }
        if (ok || done.clear_transcript_on_error)
            && let Some(wm) = done.transcript_watermark
        {
            self.transcript_buffer.clear_up_to(wm);
        }
        // Single-source OrchestratorRole::Tool SQLite persistence.
        info!(
            call_id = %done.call_id,
            tool = %done.name,
            ok,
            summary = %log_text,
            "orchestrator tool call completed"
        );
        self.persist_message(
            OrchestratorRole::Tool,
            &log_text,
            Some(done.name.clone()),
            Some(ok),
        );
        self.emit_event(HarnessEvent::ToolCompleted {
            call_id: done.call_id.clone(),
            name: done.name.clone(),
            ok,
        });

        if let Some(session) = self.session.as_mut() {
            match session
                .send_tool_output(&done.call_id, &done.name, &done.output)
                .await
            {
                Ok(()) => {
                    self.awaiting_tool_response_since = Some(Instant::now());
                }
                Err(err) => {
                    warn!(%err, tool = %done.name, "failed to send tool output to session");
                }
            }
        }
        self.maybe_flush_pending_tools_sync().await;
        self.maybe_flush_pending_instructions_sync().await;
    }

    async fn handle_model_event(
        &mut self,
        ev: ModelEvent,
        spk_tx: &mpsc::UnboundedSender<Vec<u8>>,
        tool_done_tx: &mpsc::UnboundedSender<ToolCompletion>,
        progress_tx: &mpsc::Sender<ToolProgressEvent>,
    ) {
        match ev {
            ModelEvent::Connected { provider, resumed } => {
                if !resumed {
                    self.runtime.set_context_usage(None);
                }
                self.mark_active();
                self.sync_voice_state_to_runtime();
                self.emit_event(HarnessEvent::Connected { provider, resumed });
            }
            ModelEvent::Disconnected { .. } => {
                self.session = None;
                self.pending_tools_sync = false;
                self.awaiting_tool_response_since = None;
                self.last_dispatch = None;
                self.cancel_all_in_flight_tools();
                self.cancel_pending_visual_switches();
                self.transcript_buffer.clear();
                self.runtime.clear_all_streaming_messages();
                self.sync_voice_state_to_runtime();
            }
            ModelEvent::SpeechStarted => {
                // Barge-in playback flush.
                self.playback_ring.flush();
                self.cancel_pending_visual_switches();
                self.awaiting_tool_response_since = None;
                self.last_dispatch = None;
                self.activity.user_speaking = true;
                self.activity.output_audio_playing = false;
                self.activity.playback_ends_at_ms = 0;
                self.mark_active();
                self.runtime
                    .begin_streaming_message(OrchestratorRole::User, None);
                self.sync_voice_state_to_runtime();
            }
            ModelEvent::SpeechStopped => {
                self.activity.user_speaking = false;
                self.mark_active();
                self.sync_voice_state_to_runtime();
                self.maybe_flush_pending_tools_sync().await;
                self.maybe_flush_pending_instructions_sync().await;
            }
            ModelEvent::UserTranscriptDelta { item_id, delta } => {
                self.mark_active();
                if !delta.trim().is_empty() {
                    self.last_dispatch = None;
                }
                self.transcript_buffer.push_user_delta(&delta);
                self.runtime.append_streaming_delta(
                    OrchestratorRole::User,
                    item_id.as_deref(),
                    &delta,
                );
            }
            ModelEvent::UserTranscriptCompleted {
                item_id,
                transcript,
            } => {
                self.mark_active();
                if !transcript.trim().is_empty() {
                    self.last_dispatch = None;
                }
                self.transcript_buffer.complete_user_turn(&transcript);
                self.runtime
                    .finish_streaming_message(OrchestratorRole::User, item_id.as_deref());
                if !transcript.trim().is_empty() {
                    self.persist_message(OrchestratorRole::User, &transcript, None, None);
                }
            }
            ModelEvent::AssistantResponseStarted => {
                self.awaiting_tool_response_since = None;
                self.activity.assistant_responding = true;
                self.mark_active();
                self.sync_voice_state_to_runtime();
            }
            ModelEvent::AssistantAudioDelta { pcm16_24k } => {
                self.awaiting_tool_response_since = None;
                self.activity.assistant_responding = true;
                self.activity.output_audio_playing = true;
                let now = self.now_ms();
                let chunk_ms = (pcm16_24k.len() as u64 * 1000) / (REALTIME_SAMPLE_RATE as u64 * 2);
                if chunk_ms > 0 {
                    let base = self.activity.playback_ends_at_ms.max(now);
                    self.activity.playback_ends_at_ms = base.saturating_add(chunk_ms);
                }
                self.mark_active();
                let _ = spk_tx.send(pcm16_24k);
                self.sync_voice_state_to_runtime();
            }
            ModelEvent::AssistantAudioBufferStarted => {
                self.activity.output_audio_playing = true;
                self.mark_active();
                self.sync_voice_state_to_runtime();
            }
            ModelEvent::AssistantAudioBufferStopped => {
                self.activity.output_audio_playing = false;
                self.mark_active();
                self.sync_voice_state_to_runtime();
                self.maybe_flush_pending_tools_sync().await;
                self.maybe_flush_pending_instructions_sync().await;
            }
            ModelEvent::AssistantTranscriptDelta { delta } => {
                self.mark_active();
                self.runtime
                    .append_streaming_delta(OrchestratorRole::Assistant, None, &delta);
                let active_agents = self.active_agents_for_visual_focus();
                let matched = self
                    .visual_focus_follower
                    .push_delta(&delta, &active_agents);
                self.schedule_visual_switches(matched).await;
            }
            ModelEvent::AssistantTranscriptCompleted { transcript } => {
                self.mark_active();
                self.transcript_buffer.complete_assistant_turn(&transcript);
                self.runtime
                    .finish_streaming_message(OrchestratorRole::Assistant, None);
                let active_agents = self.active_agents_for_visual_focus();
                let matched = self.visual_focus_follower.flush(&active_agents);
                self.schedule_visual_switches(matched).await;
                if !transcript.trim().is_empty() {
                    self.persist_message(OrchestratorRole::Assistant, &transcript, None, None);
                }
            }
            ModelEvent::ToolCallRequested {
                call_id,
                name,
                mut arguments,
            } => {
                info!(call_id = %call_id, tool = %name, "orchestrator tool call requested");
                debug!(call_id = %call_id, tool = %name, args = %arguments, "orchestrator tool call arguments");
                self.mark_active();
                self.runtime
                    .clear_streaming_message(OrchestratorRole::Assistant);
                if name == "dispatch_to_agent"
                    && let Some((agent_id, dedup_output)) =
                        self.match_duplicate_dispatch(&arguments)
                {
                    info!(
                        call_id = %call_id,
                        tool = %name,
                        agent_id = %agent_id,
                        "deduplicated duplicate dispatch_to_agent tool call without new user speech"
                    );
                    self.emit_event(HarnessEvent::ToolCompleted {
                        call_id: call_id.clone(),
                        name: name.clone(),
                        ok: true,
                    });
                    if let Some(session) = self.session.as_mut() {
                        match session
                            .send_tool_output(&call_id, &name, &dedup_output)
                            .await
                        {
                            Ok(()) => {
                                self.awaiting_tool_response_since = Some(Instant::now());
                            }
                            Err(err) => {
                                warn!(%err, tool = %name, "failed to send deduplicated tool output to session");
                            }
                        }
                    }
                    return;
                }
                if name == "call_skill"
                    && !has_non_empty_str_arg(&arguments, "prompt")
                    && let Some(obj) = arguments.as_object_mut()
                {
                    obj.remove("prompt");
                }
                let pending_focus_waits: Vec<watch::Receiver<bool>> =
                    if matches!(name.as_str(), "dispatch_to_agent" | "call_skill") {
                        self.in_flight_tools
                            .values()
                            .filter(|t| t.changes_focus && !t.cancelled)
                            .map(|t| t.done_rx.clone())
                            .collect()
                    } else {
                        Vec::new()
                    };
                let changes_focus = match name.as_str() {
                    "switch_focus" | "drain_attention_queue" => true,
                    "create_agent" => arguments
                        .get("focus")
                        .and_then(Value::as_bool)
                        .unwrap_or(true),
                    "dispatch_to_agent"
                    | "call_skill"
                    | "read_agent_context"
                    | "cancel_agent"
                    | "reset_agent_branch"
                    | "control_agent_cli" => has_non_empty_str_arg(&arguments, "agent"),
                    _ => false,
                };
                let transcript_plan = plan_tool_transcript(
                    &name,
                    &arguments,
                    &self.runtime,
                    &self.transcript_buffer,
                    !pending_focus_waits.is_empty(),
                );
                let (cancel_tx, cancel_rx) = watch::channel(false);
                let (done_tx, done_rx) = watch::channel(false);
                let ctx =
                    ToolContext::new(name.clone(), Some(cancel_rx), Some(progress_tx.clone()));
                let registry = self.registry.clone();
                let tx = tool_done_tx.clone();
                let call_id_task = call_id.clone();
                let name_task = name.clone();
                let mut cancel_rx_check = cancel_tx.subscribe();
                let task = tokio::spawn(async move {
                    let args_for_log = arguments.clone();
                    if !pending_focus_waits.is_empty()
                        && !wait_for_focus_tools(pending_focus_waits, &mut cancel_rx_check).await
                    {
                        send_cancelled_completion(
                            &done_tx,
                            &tx,
                            call_id_task,
                            name_task,
                            args_for_log,
                        );
                        return;
                    }
                    let (transcript_watermark, clear_transcript_on_error) = match transcript_plan {
                        ToolTranscriptPlan::None => (None, false),
                        ToolTranscriptPlan::ClearOnly {
                            watermark,
                            clear_on_error,
                        } => (Some(watermark), clear_on_error),
                        ToolTranscriptPlan::Refine {
                            mode,
                            target_field,
                            summarizer,
                            dialogue,
                            watermark,
                        } => {
                            if !refine_and_apply_prompt(
                                &summarizer,
                                mode,
                                dialogue,
                                target_field,
                                &mut arguments,
                                &cancel_rx_check,
                                &call_id_task,
                                &name_task,
                            )
                            .await
                            {
                                send_cancelled_completion(
                                    &done_tx,
                                    &tx,
                                    call_id_task,
                                    name_task,
                                    args_for_log,
                                );
                                return;
                            }
                            (Some(watermark), false)
                        }
                        ToolTranscriptPlan::DeferredDispatch {
                            runtime,
                            summarizer,
                            dialogue,
                            watermark,
                        } => {
                            if is_dispatch_answering_question(&arguments, &runtime) {
                                debug!(
                                    call_id = %call_id_task,
                                    tool = %name_task,
                                    reason = "answering_question",
                                    "skipped prompt refinement"
                                );
                            } else if !refine_and_apply_prompt(
                                &summarizer,
                                PromptRefinementMode::Dispatch,
                                dialogue,
                                "message",
                                &mut arguments,
                                &cancel_rx_check,
                                &call_id_task,
                                &name_task,
                            )
                            .await
                            {
                                send_cancelled_completion(
                                    &done_tx,
                                    &tx,
                                    call_id_task,
                                    name_task,
                                    args_for_log,
                                );
                                return;
                            }
                            (Some(watermark), false)
                        }
                    };
                    let dispatched_message = if name_task == "dispatch_to_agent" {
                        arguments
                            .get("message")
                            .and_then(Value::as_str)
                            .map(str::to_string)
                    } else {
                        None
                    };
                    let output = registry.execute(&name_task, arguments, ctx).await;
                    let _ = done_tx.send(true);
                    let cancelled = *cancel_rx_check.borrow();
                    let _ = tx.send(ToolCompletion {
                        call_id: call_id_task,
                        name: name_task,
                        arguments: args_for_log,
                        dispatched_message,
                        output,
                        cancelled,
                        transcript_watermark,
                        clear_transcript_on_error,
                    });
                });
                self.in_flight_tools.insert(
                    call_id,
                    InFlightTool {
                        cancel_tx,
                        cancelled: false,
                        changes_focus,
                        done_rx,
                        _task: task,
                    },
                );
                self.activity.in_flight_tool_calls = self.in_flight_tools.len();
            }
            ModelEvent::ToolCallCancelled { ids } => {
                for id in ids {
                    if let Some(entry) = self.in_flight_tools.get_mut(&id) {
                        entry.cancelled = true;
                        let _ = entry.cancel_tx.send(true);
                    }
                }
            }
            ModelEvent::TurnBoundary { .. } => {
                self.awaiting_tool_response_since = None;
                self.activity.assistant_responding = false;
                self.activity.output_audio_playing = false;
                self.mark_active();
                self.runtime
                    .clear_streaming_message(OrchestratorRole::Assistant);
                self.runtime
                    .clear_empty_streaming_message(OrchestratorRole::User);
                self.maybe_flush_pending_tools_sync().await;
                self.pending_instructions_sync = true;
                self.maybe_flush_pending_instructions_sync().await;
                self.sync_voice_state_to_runtime();
            }
            ModelEvent::UsageUpdated {
                used_tokens,
                limit_tokens,
                prompt_tokens,
                response_tokens,
                total_tokens,
            } => {
                self.runtime.set_context_usage(Some(ContextUsage {
                    used_tokens,
                    limit_tokens,
                    prompt_tokens,
                    response_tokens,
                    total_tokens,
                }));
            }
            ModelEvent::Error { message } => {
                warn!(%message, "RealtimeSession reported error");
                self.awaiting_tool_response_since = None;
                self.cancel_pending_visual_switches();
                self.runtime.clear_all_streaming_messages();
                self.runtime.set_voice_state(VoiceState::Error);
            }
        }
    }
}

fn format_tool_log(name: &str, args: &Value, output: &Value) -> (bool, String) {
    let ok = output.get("ok").and_then(Value::as_bool).unwrap_or(false);
    let mut ctx_parts: Vec<&str> = Vec::new();

    if let Some(agent) = output
        .pointer("/agent/name")
        .and_then(Value::as_str)
        .or_else(|| args.get("agent").and_then(Value::as_str))
        .or_else(|| output.get("agentId").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        ctx_parts.push(agent);
    }

    match name {
        "call_skill" => {
            if let Some(skill) = output
                .get("skill")
                .and_then(Value::as_str)
                .or_else(|| output.get("query").and_then(Value::as_str))
                .or_else(|| args.get("skill").and_then(Value::as_str))
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                ctx_parts.push(skill);
            }
        }
        "control_agent_cli" => {
            if let Some(action) = args
                .get("action")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                ctx_parts.push(action);
            }
        }
        "reset_agent_branch" => {
            if let Some(base_branch) = args
                .get("baseBranch")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                ctx_parts.push(base_branch);
            }
        }
        _ => {}
    }

    let header = if ctx_parts.is_empty() {
        name.to_string()
    } else {
        format!("{name}({})", ctx_parts.join(", "))
    };

    let text = if ok {
        format!("{header}: ok")
    } else if let Some(err) = output
        .get("error")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        format!("{header}: error: {err}")
    } else if name == "call_skill"
        && let Some(status) = output
            .get("status")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    {
        format!("{header}: {status}")
    } else {
        format!("{header}: error: unknown error")
    };

    (ok, text)
}

async fn next_session_event(
    session: &mut Option<Box<dyn RealtimeSession>>,
) -> Result<Option<ModelEvent>, hypersession_voice::VoiceError> {
    match session.as_mut() {
        Some(s) => s.next_event().await,
        None => std::future::pending().await,
    }
}

fn run_audio_thread(
    mut io: Box<dyn AudioIo>,
    gates: Arc<AudioGates>,
    playback_ring: Arc<PlaybackRingBuffer>,
    mic_tx: mpsc::Sender<Vec<u8>>,
    mut spk_rx: mpsc::UnboundedReceiver<Vec<u8>>,
    shutdown_rx: watch::Receiver<bool>,
) {
    let mut pipeline = match AudioPipeline::new(gates, playback_ring, Some(40)) {
        Ok(p) => p,
        Err(err) => {
            warn!(%err, "failed to initialize AudioPipeline");
            return;
        }
    };

    let tick = Duration::from_millis(FRAME_DURATION_MS as u64);
    let max_drift = Duration::from_millis(50);
    let mut next_tick = Instant::now();
    while !*shutdown_rx.borrow() {
        while let Ok(chunk) = spk_rx.try_recv() {
            if let Err(err) = pipeline.enqueue_playback_pcm16_24k(&chunk) {
                debug!(%err, "failed to enqueue playback PCM16");
            }
        }

        match pipeline.process_tick(io.as_mut()) {
            Ok(Some(pcm16)) => {
                let _ = mic_tx.try_send(pcm16);
            }
            Ok(None) => {}
            Err(err) => {
                debug!(%err, "audio tick failed");
            }
        }

        next_tick += tick;
        let now = Instant::now();
        if let Some(remaining) = next_tick.checked_duration_since(now) {
            std::thread::sleep(remaining);
        } else if now.duration_since(next_tick) > max_drift {
            next_tick = now;
        }
    }
}
