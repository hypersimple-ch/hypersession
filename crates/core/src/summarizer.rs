use std::collections::HashMap;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use crate::{AttentionReason, SummarizerState};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::watch;
use tracing::{debug, info, warn};

pub const SUMMARIZER_SYSTEM_PROMPT: &str = "You summarize coding-agent Agent turns for a voice Orchestrator. Use the fewest words possible—fragments fine, no filler, concrete facts only. Match the user's language when clear. Never invent file paths or results.";
pub const HISTORY_COMPACTION_SYSTEM_PROMPT: &str = "You compress earlier voice-Orchestrator conversation history into a terse rolling memory block. Keep key decisions, Agent names, blockers, pending questions, and user preferences. Omit filler and redundant status echoes. Match the user's language. Return plain compact text only, under 800 characters.";
pub const MAX_COMPACTED_HISTORY_CHARS: usize = 800;
pub const PROMPT_REFINEMENT_SYSTEM_PROMPT: &str = "\
Rewrite a spoken dialogue between a User and an Orchestrator into one clear, self-contained coding Agent prompt addressed directly to the Agent.

Rules:
- Keep only the coding task for the Agent, written strictly in the user's original language (never translate).
- Preserve all technical details from the user's words: domain terms, identifiers, file and symbol names, constraints, nuances, examples, and hint keywords. Merge clarifying exchanges into coherent prose without inventing requirements or dropping detail.
- Discard spoken fillers, hesitations, repetitions, and all Orchestrator chatter: addressing or routing prefixes, meta Q&A framing, and Agent lifecycle or setup commands (creating or spawning an Agent/worker, choosing project, model, provider, branch, name, or focus). When an earlier turn precedes an Orchestrator confirmation (such as creating the Agent), keep only the task portion if one exists, and discard setup-only turns completely.
- When `Target skill` is provided, keep only the prompt arguments for that skill and discard the skill invocation phrasing.
- Output only the refined Agent prompt as plain text, with no labels, preamble, quotes, or commentary.

Example 1:
Input:
Dialogue:
[User] Crée un nouveau worker sur hypersession.
[Orchestrator] Milou est créé sur main.
[User] Demande-lui de regarder les logs parce que ton contexte du voice orchestrator était à 20k sur 12k.

Output:
Regarde les logs parce que le contexte du voice orchestrator était à 20k sur 12k.

Example 2:
Input:
Dialogue:
[User] Spawn an agent on alpha using main to refactor compute_backoff_ms in reconnect.rs.
[Orchestrator] Keep jitter capped at 250ms?
[User] Yeah, and leave DEFAULT_IDLE_SLEEP_MS alone.

Output:
Refactor compute_backoff_ms in reconnect.rs, keep jitter capped at 250ms, and leave DEFAULT_IDLE_SLEEP_MS alone.";
const PROMPT_REFINEMENT_REASONING_EFFORT: &str = "low";
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_TRANSCRIPT_MESSAGES: usize = 6;
const MAX_TRANSCRIPT_CHARS: usize = 600;
const MAX_SUMMARY_CHARS: usize = 320;
const MAX_NEEDS_CHARS: usize = 220;
const MAX_FALLBACK_CHARS: usize = 220;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TranscriptExcerpt {
    pub role: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SummaryInput {
    pub agent_name: String,
    pub reason: AttentionReason,
    pub pending_question_text: Option<String>,
    pub error_message: Option<String>,
    pub transcript: Vec<TranscriptExcerpt>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SummaryResult {
    pub status: AttentionReason,
    pub summary: String,
    pub needs_from_user: Option<String>,
    pub used_fallback: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptDialogueRole {
    User,
    Orchestrator,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptDialogueTurn {
    pub role: PromptDialogueRole,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PromptRefinementMode {
    Dispatch,
    Skill { skill_name: String },
    InlineAgentCreate,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PromptRefinementInput {
    pub mode: PromptRefinementMode,
    pub dialogue: Vec<PromptDialogueTurn>,
}

#[derive(Debug, Deserialize)]
struct ChatCompletionResponse {
    choices: Vec<ChatChoice>,
}

#[derive(Debug, Deserialize)]
struct ChatChoice {
    message: ChatMessage,
}

#[derive(Debug, Deserialize)]
struct ChatMessage {
    content: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawSummaryPayload {
    status: String,
    summary: String,
    needs_from_user: Option<String>,
}

#[derive(Debug, Clone)]
struct SummarizerRuntimeConfig {
    api_url: String,
    api_key: Option<String>,
    model: String,
}

#[derive(Debug, Clone, Copy)]
struct SummarizerTrackerInner {
    has_api_key: bool,
    in_flight: usize,
    last_failed: bool,
}

fn compute_summarizer_state(inner: &SummarizerTrackerInner) -> SummarizerState {
    if inner.in_flight > 0 {
        SummarizerState::Working
    } else if !inner.has_api_key {
        SummarizerState::Down
    } else if inner.last_failed {
        SummarizerState::Error
    } else {
        SummarizerState::Up
    }
}

struct SummarizerStatusTracker {
    inner: Mutex<SummarizerTrackerInner>,
    state_tx: watch::Sender<SummarizerState>,
}

impl SummarizerStatusTracker {
    fn new(has_api_key: bool) -> Self {
        let inner = SummarizerTrackerInner {
            has_api_key,
            in_flight: 0,
            last_failed: false,
        };
        let initial = compute_summarizer_state(&inner);
        let (state_tx, _) = watch::channel(initial);
        Self {
            inner: Mutex::new(inner),
            state_tx,
        }
    }

    fn publish(&self, next: SummarizerState) {
        self.state_tx.send_if_modified(|cur| {
            if *cur != next {
                *cur = next;
                true
            } else {
                false
            }
        });
    }

    fn set_has_api_key(&self, has_api_key: bool) {
        let next = {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            inner.has_api_key = has_api_key;
            inner.last_failed = false;
            compute_summarizer_state(&inner)
        };
        self.publish(next);
    }

    fn begin_request(self: &Arc<Self>) -> InFlightGuard {
        let next = {
            let mut inner = self
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            inner.in_flight = inner.in_flight.saturating_add(1);
            compute_summarizer_state(&inner)
        };
        self.publish(next);
        InFlightGuard {
            tracker: Arc::clone(self),
            finished: false,
        }
    }
}

struct InFlightGuard {
    tracker: Arc<SummarizerStatusTracker>,
    finished: bool,
}

impl InFlightGuard {
    fn finish(mut self, succeeded: bool) {
        self.finished = true;
        let next = {
            let mut inner = self
                .tracker
                .inner
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            inner.in_flight = inner.in_flight.saturating_sub(1);
            inner.last_failed = !succeeded;
            compute_summarizer_state(&inner)
        };
        self.tracker.publish(next);
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        if !self.finished {
            let next = {
                let mut inner = self
                    .tracker
                    .inner
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                inner.in_flight = inner.in_flight.saturating_sub(1);
                compute_summarizer_state(&inner)
            };
            self.tracker.publish(next);
        }
    }
}

#[derive(Clone)]
pub struct TurnSummarizer {
    client: Client,
    config: Arc<RwLock<SummarizerRuntimeConfig>>,
    tracker: Arc<SummarizerStatusTracker>,
}

impl TurnSummarizer {
    pub fn new(api_url: String, api_key: Option<String>, model: String) -> Self {
        let client = Client::builder()
            .timeout(DEFAULT_TIMEOUT)
            .build()
            .unwrap_or_else(|_| Client::new());
        let normalized_key = normalize_api_key(api_key);
        let tracker = Arc::new(SummarizerStatusTracker::new(normalized_key.is_some()));
        Self {
            client,
            config: Arc::new(RwLock::new(SummarizerRuntimeConfig {
                api_url,
                api_key: normalized_key,
                model,
            })),
            tracker,
        }
    }

    pub fn state(&self) -> SummarizerState {
        *self.tracker.state_tx.borrow()
    }

    pub fn subscribe_state(&self) -> watch::Receiver<SummarizerState> {
        self.tracker.state_tx.subscribe()
    }

    pub fn from_config(config: &crate::AppConfig) -> Self {
        let (api_url, api_key, model) = config.effective_summarizer_config();
        Self::new(api_url, api_key, model)
    }

    /// Updates the live endpoint URL, API key, and model across all clones using
    /// safe key/endpoint pairing from `AppConfig::effective_summarizer_config`.
    pub fn apply_config(&self, config: &crate::AppConfig) {
        let (api_url, api_key, model) = config.effective_summarizer_config();
        self.store_runtime_config(api_url, api_key, model);
    }

    /// Updates the live endpoint URL, API key, and model from persisted SQLite
    /// `settings` entries. Reads only summarizer and provider API key entries
    /// so unrelated invalid settings never block live refresh.
    pub fn apply_settings_entries(&self, entries: &HashMap<String, Option<String>>) {
        if entries.is_empty() {
            return;
        }
        let opt = |key: &str| entries.get(key).and_then(|v| v.as_deref());
        let (api_url, api_key, model) = crate::config::resolve_summarizer_config_fields(
            opt("summarizer_api_url"),
            opt("summarizer_model"),
            None,
            opt("summarizer_api_key"),
            opt("gemini_api_key"),
            opt("openai_api_key"),
        );
        self.store_runtime_config(api_url, api_key, model);
    }

    fn store_runtime_config(&self, api_url: String, api_key: Option<String>, model: String) {
        let normalized_key = normalize_api_key(api_key);
        let has_key = normalized_key.is_some();
        {
            let mut guard = self
                .config
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.api_url = api_url;
            guard.api_key = normalized_key;
            guard.model = model;
        }
        self.tracker.set_has_api_key(has_key);
    }

    fn snapshot_config(&self) -> SummarizerRuntimeConfig {
        self.config
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn with_timeout(mut self, timeout: Duration) -> Self {
        self.client = Client::builder()
            .timeout(timeout)
            .build()
            .unwrap_or_else(|_| Client::new());
        self
    }

    pub async fn summarize(&self, input: &SummaryInput) -> SummaryResult {
        let cfg = self.snapshot_config();
        let transcript_excerpts = input.transcript.len();
        if cfg.api_key.is_none() {
            let fallback = deterministic_fallback_summary(input);
            info!(
                agent = %input.agent_name,
                reason = input.reason.as_str(),
                transcript_excerpts,
                used_fallback = true,
                fallback_reason = "missing_api_key",
                "summarizer turn summary skipped; using fallback"
            );
            debug!(
                agent = %input.agent_name,
                status = fallback.status.as_str(),
                used_fallback = true,
                summary = %fallback.summary,
                needs_from_user = fallback.needs_from_user.as_deref().unwrap_or(""),
                "summarizer turn summary payload"
            );
            return fallback;
        }

        let started = Instant::now();
        let guard = self.tracker.begin_request();
        match self.call_api(&cfg, input).await {
            Ok(res) => {
                guard.finish(true);
                info!(
                    agent = %input.agent_name,
                    model = %cfg.model,
                    reason = input.reason.as_str(),
                    status = res.status.as_str(),
                    transcript_excerpts,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    used_fallback = false,
                    summary_chars = res.summary.chars().count(),
                    has_needs_from_user = res.needs_from_user.is_some(),
                    "summarizer turn summary completed"
                );
                debug!(
                    agent = %input.agent_name,
                    status = res.status.as_str(),
                    summary = %res.summary,
                    needs_from_user = res.needs_from_user.as_deref().unwrap_or(""),
                    "summarizer turn summary payload"
                );
                res
            }
            Err(err) => {
                guard.finish(false);
                let fallback = deterministic_fallback_summary(input);
                warn!(
                    agent = %input.agent_name,
                    model = %cfg.model,
                    reason = input.reason.as_str(),
                    transcript_excerpts,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    used_fallback = true,
                    err = %err,
                    "summarizer turn summary failed; using fallback"
                );
                debug!(
                    agent = %input.agent_name,
                    status = fallback.status.as_str(),
                    used_fallback = true,
                    summary = %fallback.summary,
                    needs_from_user = fallback.needs_from_user.as_deref().unwrap_or(""),
                    "summarizer turn summary payload"
                );
                fallback
            }
        }
    }

    async fn post_chat_completion_text(
        &self,
        cfg: &SummarizerRuntimeConfig,
        body: &Value,
    ) -> Result<String, String> {
        let api_key = cfg
            .api_key
            .as_deref()
            .ok_or_else(|| "missing API key".to_string())?;
        let resp = self
            .client
            .post(&cfg.api_url)
            .bearer_auth(api_key)
            .json(body)
            .send()
            .await
            .map_err(|err| format!("request failed: {err}"))?;
        let status = resp.status();
        if !status.is_success() {
            return Err(format!("HTTP status {status}"));
        }
        let parsed: ChatCompletionResponse = resp
            .json()
            .await
            .map_err(|err| format!("invalid JSON response: {err}"))?;
        parsed
            .choices
            .first()
            .and_then(|c| c.message.content.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .ok_or_else(|| "empty completion content".to_string())
    }

    async fn call_api(
        &self,
        cfg: &SummarizerRuntimeConfig,
        input: &SummaryInput,
    ) -> Result<SummaryResult, String> {
        let body = json!({
            "model": cfg.model,
            "temperature": 0.1,
            "messages": [
                {
                    "role": "system",
                    "content": SUMMARIZER_SYSTEM_PROMPT,
                },
                {
                    "role": "user",
                    "content": build_user_prompt(input),
                }
            ],
            "response_format": {
                "type": "json_schema",
                "json_schema": {
                    "name": "agent_turn_summary",
                    "strict": true,
                    "schema": {
                        "type": "object",
                        "additionalProperties": false,
                        "properties": {
                            "status": {
                                "type": "string",
                                "enum": ["completed", "needs_input", "failed"]
                            },
                            "summary": {
                                "type": "string",
                                "description": "1 ultra-short sentence (max 15 words) of what the Agent did or hit."
                            },
                            "needs_from_user": {
                                "type": ["string", "null"],
                                "description": "Ultra-short phrase (max 10 words) of what the user must decide/answer, or null if informational."
                            }
                        },
                        "required": ["status", "summary", "needs_from_user"]
                    }
                }
            }
        });

        let content = self.post_chat_completion_text(cfg, &body).await?;
        let raw: RawSummaryPayload = serde_json::from_str(&content)
            .map_err(|err| format!("invalid summary JSON payload: {err}"))?;
        let status = AttentionReason::parse(&raw.status).unwrap_or(input.reason);
        let summary = compact_text(&raw.summary, MAX_SUMMARY_CHARS);
        if summary.is_empty() {
            return Err("empty summary text".to_string());
        }
        let needs_from_user = raw
            .needs_from_user
            .as_deref()
            .map(|s| compact_text(s, MAX_NEEDS_CHARS))
            .filter(|s| !s.is_empty());

        Ok(SummaryResult {
            status,
            summary,
            needs_from_user,
            used_fallback: false,
        })
    }

    pub async fn compact_conversation_history(
        &self,
        previous_summary: Option<&str>,
        messages: &[crate::OrchestratorMessage],
    ) -> String {
        if messages.is_empty() {
            return previous_summary
                .map(|s| compact_text(s, MAX_COMPACTED_HISTORY_CHARS))
                .unwrap_or_default();
        }

        let cfg = self.snapshot_config();
        if cfg.api_key.is_none() {
            return deterministic_compact_history(
                previous_summary,
                messages,
                MAX_COMPACTED_HISTORY_CHARS,
            );
        }

        let Some(user_prompt) = build_compact_history_user_prompt(previous_summary, messages)
        else {
            return deterministic_compact_history(
                previous_summary,
                messages,
                MAX_COMPACTED_HISTORY_CHARS,
            );
        };

        let started = Instant::now();
        let guard = self.tracker.begin_request();
        match self.call_compact_api(&cfg, &user_prompt).await {
            Ok(summary) if !summary.is_empty() => {
                guard.finish(true);
                info!(
                    model = %cfg.model,
                    messages = messages.len(),
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    summary_chars = summary.chars().count(),
                    "summarizer history compaction completed"
                );
                summary
            }
            Ok(_) => {
                guard.finish(false);
                warn!(
                    model = %cfg.model,
                    messages = messages.len(),
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    err = "empty response",
                    "summarizer history compaction failed; using fallback"
                );
                deterministic_compact_history(
                    previous_summary,
                    messages,
                    MAX_COMPACTED_HISTORY_CHARS,
                )
            }
            Err(err) => {
                guard.finish(false);
                warn!(
                    model = %cfg.model,
                    messages = messages.len(),
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    err = %err,
                    "summarizer history compaction failed; using fallback"
                );
                deterministic_compact_history(
                    previous_summary,
                    messages,
                    MAX_COMPACTED_HISTORY_CHARS,
                )
            }
        }
    }

    async fn call_compact_api(
        &self,
        cfg: &SummarizerRuntimeConfig,
        user_prompt: &str,
    ) -> Result<String, String> {
        let body = json!({
            "model": cfg.model,
            "temperature": 0.1,
            "messages": [
                { "role": "system", "content": HISTORY_COMPACTION_SYSTEM_PROMPT },
                { "role": "user", "content": user_prompt }
            ]
        });

        let content = self.post_chat_completion_text(cfg, &body).await?;
        Ok(compact_text(&content, MAX_COMPACTED_HISTORY_CHARS))
    }

    pub async fn refine_prompt(&self, input: &PromptRefinementInput) -> String {
        let mode = refinement_mode_label(&input.mode);
        let turns = input.dialogue.len();
        let fallback = deterministic_fallback_refined_prompt(input);
        if fallback.is_empty() {
            return String::new();
        }

        let cfg = self.snapshot_config();
        if cfg.api_key.is_none() {
            info!(
                mode,
                turns,
                used_fallback = true,
                reason = "missing_api_key",
                refined_chars = fallback.chars().count(),
                "summarizer prompt refinement skipped; using fallback"
            );
            return fallback;
        }

        let started = Instant::now();
        let guard = self.tracker.begin_request();
        match self.call_refine_prompt_api(&cfg, input).await {
            Ok(refined) if !refined.is_empty() => {
                guard.finish(true);
                info!(
                    mode,
                    model = %cfg.model,
                    turns,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    used_fallback = false,
                    raw_chars = fallback.chars().count(),
                    refined_chars = refined.chars().count(),
                    "summarizer prompt refinement completed"
                );
                debug!(
                    mode,
                    raw = %fallback,
                    refined = %refined,
                    "summarizer prompt refinement payload"
                );
                refined
            }
            Ok(_) => {
                guard.finish(false);
                warn!(
                    mode,
                    model = %cfg.model,
                    turns,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    used_fallback = true,
                    err = "empty response",
                    "summarizer prompt refinement failed; using fallback"
                );
                fallback
            }
            Err(err) => {
                guard.finish(false);
                warn!(
                    mode,
                    model = %cfg.model,
                    turns,
                    elapsed_ms = started.elapsed().as_millis() as u64,
                    used_fallback = true,
                    err = %err,
                    "summarizer prompt refinement failed; using fallback"
                );
                fallback
            }
        }
    }

    async fn call_refine_prompt_api(
        &self,
        cfg: &SummarizerRuntimeConfig,
        input: &PromptRefinementInput,
    ) -> Result<String, String> {
        let user_prompt = build_prompt_refinement_user_prompt(input)?;
        let mut body = json!({
            "model": cfg.model,
            "temperature": 0.1,
            "messages": [
                { "role": "system", "content": PROMPT_REFINEMENT_SYSTEM_PROMPT },
                { "role": "user", "content": user_prompt }
            ]
        });
        if supports_reasoning_effort(&cfg.model) {
            body["reasoning_effort"] = json!(PROMPT_REFINEMENT_REASONING_EFFORT);
        }

        self.post_chat_completion_text(cfg, &body).await
    }
}

fn supports_reasoning_effort(model: &str) -> bool {
    let m = model.trim().to_ascii_lowercase();
    m.starts_with("gemini-")
        || m.starts_with("o1")
        || m.starts_with("o3")
        || m.starts_with("o4")
        || m.starts_with("gpt-5")
}

fn refinement_mode_label(mode: &PromptRefinementMode) -> &'static str {
    match mode {
        PromptRefinementMode::Dispatch => "dispatch",
        PromptRefinementMode::Skill { .. } => "skill",
        PromptRefinementMode::InlineAgentCreate => "inline_agent_create",
    }
}

fn build_compact_history_user_prompt(
    previous_summary: Option<&str>,
    messages: &[crate::OrchestratorMessage],
) -> Option<String> {
    let mut user_parts = Vec::new();
    if let Some(prev) = previous_summary.map(str::trim).filter(|s| !s.is_empty()) {
        user_parts.push(format!("Previous summary:\n{prev}"));
    }
    let lines: Vec<String> = messages
        .iter()
        .filter_map(|m| {
            let text = compact_text(&m.text, 240);
            if text.is_empty() {
                None
            } else {
                let label = match m.role {
                    crate::OrchestratorRole::User => "User",
                    crate::OrchestratorRole::Assistant => "Orchestrator",
                    crate::OrchestratorRole::Tool => "Tool",
                    crate::OrchestratorRole::System => "Context",
                };
                Some(format!("[{label}] {text}"))
            }
        })
        .collect();
    if lines.is_empty() {
        return None;
    }
    user_parts.push(format!("New messages to fold in:\n{}", lines.join("\n")));
    Some(user_parts.join("\n\n"))
}

fn build_prompt_refinement_user_prompt(input: &PromptRefinementInput) -> Result<String, String> {
    let lines: Vec<String> = input
        .dialogue
        .iter()
        .filter_map(|turn| {
            let text = turn.text.trim();
            if text.is_empty() {
                None
            } else {
                let label = match turn.role {
                    PromptDialogueRole::User => "User",
                    PromptDialogueRole::Orchestrator => "Orchestrator",
                };
                Some(format!("[{label}] {text}"))
            }
        })
        .collect();
    if lines.is_empty() {
        return Err("empty dialogue".to_string());
    }

    match &input.mode {
        PromptRefinementMode::Skill { skill_name } => {
            let trimmed = skill_name.trim();
            if trimmed.is_empty() {
                Ok(format!("Dialogue:\n{}", lines.join("\n")))
            } else {
                Ok(format!("Target skill: {trimmed}\n\nDialogue:\n{}", lines.join("\n")))
            }
        }
        PromptRefinementMode::Dispatch | PromptRefinementMode::InlineAgentCreate => {
            Ok(format!("Dialogue:\n{}", lines.join("\n")))
        }
    }
}

fn normalize_api_key(api_key: Option<String>) -> Option<String> {
    api_key
        .map(|k| k.trim().to_string())
        .filter(|k| !k.is_empty())
}

pub fn build_user_prompt(input: &SummaryInput) -> String {
    let mut parts = Vec::new();
    parts.push(format!("Agent: {}", input.agent_name));
    parts.push(format!("Event reason: {}", input.reason.as_str()));

    if let Some(q) = input
        .pending_question_text
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(format!("Pending structured question: {q}"));
    }

    if let Some(err) = input
        .error_message
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        parts.push(format!("Error: {err}"));
    }

    let start = input.transcript.len().saturating_sub(MAX_TRANSCRIPT_MESSAGES);
    let recent: Vec<String> = input.transcript[start..]
        .iter()
        .filter_map(|m| {
            let text = compact_text(&m.text, MAX_TRANSCRIPT_CHARS);
            if text.is_empty() {
                None
            } else {
                Some(format!("{}: {}", m.role.to_ascii_uppercase(), text))
            }
        })
        .collect();
    if !recent.is_empty() {
        parts.push(format!("Recent exchange:\n{}", recent.join("\n")));
    }

    parts.join("\n\n")
}

pub fn deterministic_fallback_summary(input: &SummaryInput) -> SummaryResult {
    let last_assistant = input
        .transcript
        .iter()
        .rev()
        .find(|m| {
            m.role.eq_ignore_ascii_case("assistant") && !m.text.trim().is_empty()
        })
        .map(|m| m.text.as_str());
    let last_any = input
        .transcript
        .iter()
        .rev()
        .find(|m| !m.text.trim().is_empty())
        .map(|m| m.text.as_str());

    match input.reason {
        AttentionReason::Failed => {
            let err_text = input
                .error_message
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("Turn failed with an error.");
            let summary = compact_text(
                &format!(
                    "{} failed: {}",
                    input.agent_name,
                    compact_text(err_text, MAX_FALLBACK_CHARS)
                ),
                MAX_SUMMARY_CHARS,
            );
            SummaryResult {
                status: AttentionReason::Failed,
                summary,
                needs_from_user: Some(
                    "Check the error and decide whether to retry, adjust instructions, or cancel."
                        .to_string(),
                ),
                used_fallback: true,
            }
        }
        AttentionReason::NeedsInput => {
            let q = input
                .pending_question_text
                .as_deref()
                .filter(|s| !s.trim().is_empty())
                .or(last_assistant)
                .or(last_any)
                .unwrap_or("Agent needs clarification to proceed.");
            let text = compact_text(q, MAX_FALLBACK_CHARS);
            SummaryResult {
                status: AttentionReason::NeedsInput,
                summary: text.clone(),
                needs_from_user: Some(text),
                used_fallback: true,
            }
        }
        AttentionReason::Completed => {
            let fallback_default = format!("{} completed its turn.", input.agent_name);
            let raw = last_assistant.or(last_any).unwrap_or(&fallback_default);
            let text = compact_text(raw, MAX_FALLBACK_CHARS);
            let needs_from_user = if text.ends_with('?') {
                text.clone()
            } else {
                "Review result or give next instruction.".to_string()
            };
            SummaryResult {
                status: AttentionReason::Completed,
                summary: text,
                needs_from_user: Some(needs_from_user),
                used_fallback: true,
            }
        }
        AttentionReason::Interrupted => SummaryResult {
            status: AttentionReason::Interrupted,
            summary: format!("{} stopped unexpectedly.", input.agent_name),
            needs_from_user: Some("Restore or archive this Agent.".to_string()),
            used_fallback: true,
        },
        AttentionReason::Idle => SummaryResult {
            status: AttentionReason::Idle,
            summary: format!("{} is idle and ready for instructions.", input.agent_name),
            needs_from_user: Some("Give a task or archive this Agent.".to_string()),
            used_fallback: true,
        },
    }
}

pub fn deterministic_fallback_refined_prompt(input: &PromptRefinementInput) -> String {
    input
        .dialogue
        .iter()
        .filter(|turn| turn.role == PromptDialogueRole::User)
        .flat_map(|turn| turn.text.split_whitespace())
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn compact_text(input: &str, max_chars: usize) -> String {
    let collapsed = input.split_whitespace().collect::<Vec<_>>().join(" ");
    if max_chars == 0 || collapsed.chars().count() <= max_chars {
        return collapsed;
    }
    let keep = max_chars.saturating_sub(1);
    let mut out: String = collapsed.chars().take(keep).collect();
    out.push('…');
    out
}

fn is_bare_tool_ok(text: &str) -> bool {
    text.ends_with(" ok") && !text.contains('(') && !text.contains(':')
}

pub fn deterministic_compact_history(
    previous_summary: Option<&str>,
    messages: &[crate::OrchestratorMessage],
    max_chars: usize,
) -> String {
    if max_chars == 0 {
        return String::new();
    }

    let prev = previous_summary.map(str::trim).filter(|s| !s.is_empty());

    let has_conversational = messages.iter().any(|m| {
        matches!(
            m.role,
            crate::OrchestratorRole::User | crate::OrchestratorRole::Assistant
        )
    });

    let mut new_lines = Vec::new();
    for m in messages {
        let text = compact_text(&m.text, 180);
        if text.is_empty() {
            continue;
        }
        // Deprioritize bare "<tool> ok" echoes when conversational turns are present.
        if has_conversational
            && m.role == crate::OrchestratorRole::Tool
            && m.tool_ok == Some(true)
            && is_bare_tool_ok(&text)
        {
            continue;
        }
        let label = match m.role {
            crate::OrchestratorRole::User => "U",
            crate::OrchestratorRole::Assistant => "O",
            crate::OrchestratorRole::Tool => "T",
            crate::OrchestratorRole::System => "C",
        };
        new_lines.push(format!("{label}: {text}"));
    }

    if new_lines.is_empty() {
        return prev.map(|s| compact_text(s, max_chars)).unwrap_or_default();
    }

    let prev_part = prev.map(|s| {
        let cap = (max_chars / 2).max(1);
        compact_text(s, cap)
    });
    let reserved = prev_part
        .as_ref()
        .map(|s| s.chars().count() + 3) // " | "
        .unwrap_or(0);
    let remaining = max_chars.saturating_sub(reserved);

    let mut chosen_rev = Vec::new();
    let mut used = 0usize;
    for line in new_lines.into_iter().rev() {
        let add_len = line.chars().count() + usize::from(!chosen_rev.is_empty()) * 3;
        if !chosen_rev.is_empty() && used + add_len > remaining {
            break;
        }
        used += add_len;
        chosen_rev.push(line);
    }
    chosen_rev.reverse();

    let combined = match prev_part {
        Some(p) if !p.is_empty() => format!("{p} | {}", chosen_rev.join(" | ")),
        _ => chosen_rev.join(" | "),
    };
    compact_text(&combined, max_chars)
}
