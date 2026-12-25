use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use crate::AttentionReason;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::json;

pub const SUMMARIZER_SYSTEM_PROMPT: &str = "You summarize coding-agent Worker turns for a voice Orchestrator. Use the fewest words possible—fragments fine, no filler, concrete facts only. Match the user's language when clear. Never invent file paths or results.";
pub const HISTORY_COMPACTION_SYSTEM_PROMPT: &str = "You compress earlier voice-Orchestrator conversation history into a terse rolling memory block. Keep key decisions, Worker names, blockers, pending questions, and user preferences. Omit filler and redundant status echoes. Match the user's language. Return plain compact text only, under 800 characters.";
pub const MAX_COMPACTED_HISTORY_CHARS: usize = 800;
pub const PROMPT_REFINEMENT_SYSTEM_PROMPT: &str = "You transform raw spoken transcripts (and optional intervening Orchestrator clarifying questions) into a clear, self-contained coding Worker prompt. Restructure hesitant or rambling speech into clear, coherent prose strictly in the user's original language: never translate. Preserve 100% of domain terms, technical identifiers, file and symbol names, constraints, nuances, examples, and loose hint keywords. Strip fillers, hesitations, verbal connectors, repetitions, Orchestrator addressing prefixes (such as \"dis lui de\", \"transmets au worker\", \"tell the worker to\"), meta Q&A framing, and target routing or project selection framing. Merge clarifying exchanges into one unified prompt without inventing requirements or summarizing away detail. Follow the target mode instructions: for Dispatch, strip addressing and routing framing; for Skill, strip skill invocation framing and keep only the prompt arguments; for InlineWorkerCreate, strip project, model, provider, branch, and Worker naming setup phrasing and keep only the task instructions. Output only the refined Worker prompt as plain text, with no preamble, quotes, or commentary.";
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
    pub worker_name: String,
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
    InlineWorkerCreate,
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

#[derive(Clone)]
pub struct TurnSummarizer {
    client: Client,
    config: Arc<RwLock<SummarizerRuntimeConfig>>,
}

impl TurnSummarizer {
    pub fn new(api_url: String, api_key: Option<String>, model: String) -> Self {
        let client = Client::builder()
            .timeout(DEFAULT_TIMEOUT)
            .build()
            .unwrap_or_else(|_| Client::new());
        Self {
            client,
            config: Arc::new(RwLock::new(SummarizerRuntimeConfig {
                api_url,
                api_key: normalize_api_key(api_key),
                model,
            })),
        }
    }

    pub fn from_config(config: &crate::AppConfig) -> Self {
        let (api_url, api_key, model) = config.effective_summarizer_config();
        Self::new(api_url, api_key, model)
    }

    /// Updates the live endpoint URL, API key, and model across all clones using
    /// safe key/endpoint pairing from `AppConfig::effective_summarizer_config`.
    pub fn apply_config(&self, config: &crate::AppConfig) {
        let (api_url, api_key, model) = config.effective_summarizer_config();
        let mut guard = self
            .config
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.api_url = api_url;
        guard.api_key = normalize_api_key(api_key);
        guard.model = model;
    }

    /// Updates the live endpoint URL, API key, and model from persisted SQLite
    /// `settings` entries. Empty maps and invalid unrelated fields are ignored.
    pub fn apply_settings_entries(&self, entries: &HashMap<String, Option<String>>) {
        if entries.is_empty() {
            return;
        }
        if let Ok(cfg) =
            crate::AppConfig::from_settings_entries(PathBuf::new(), PathBuf::new(), entries)
        {
            self.apply_config(&cfg);
        }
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
        let Some(api_key) = cfg.api_key.as_deref() else {
            return deterministic_fallback_summary(input);
        };

        match self.call_api(&cfg.api_url, api_key, &cfg.model, input).await {
            Ok(res) => res,
            Err(_) => deterministic_fallback_summary(input),
        }
    }

    async fn call_api(
        &self,
        api_url: &str,
        api_key: &str,
        model: &str,
        input: &SummaryInput,
    ) -> Result<SummaryResult, ()> {
        let body = json!({
            "model": model,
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
                    "name": "worker_turn_summary",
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
                                "description": "1 ultra-short sentence (max 15 words) of what the Worker did or hit."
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

        let resp = self
            .client
            .post(api_url)
            .bearer_auth(api_key)
            .json(&body)
            .send()
            .await
            .map_err(|_| ())?;

        if !resp.status().is_success() {
            return Err(());
        }

        let parsed: ChatCompletionResponse = resp.json().await.map_err(|_| ())?;
        let content = parsed
            .choices
            .first()
            .and_then(|c| c.message.content.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or(())?;

        let raw: RawSummaryPayload = serde_json::from_str(content).map_err(|_| ())?;
        let status = AttentionReason::parse(&raw.status).unwrap_or(input.reason);
        let summary = compact_text(&raw.summary, MAX_SUMMARY_CHARS);
        if summary.is_empty() {
            return Err(());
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
        let Some(api_key) = cfg.api_key.as_deref() else {
            return deterministic_compact_history(
                previous_summary,
                messages,
                MAX_COMPACTED_HISTORY_CHARS,
            );
        };

        match self
            .call_compact_api(&cfg.api_url, api_key, &cfg.model, previous_summary, messages)
            .await
        {
            Ok(summary) if !summary.is_empty() => summary,
            _ => deterministic_compact_history(
                previous_summary,
                messages,
                MAX_COMPACTED_HISTORY_CHARS,
            ),
        }
    }

    async fn call_compact_api(
        &self,
        api_url: &str,
        api_key: &str,
        model: &str,
        previous_summary: Option<&str>,
        messages: &[crate::OrchestratorMessage],
    ) -> Result<String, ()> {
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
            return Err(());
        }
        user_parts.push(format!("New messages to fold in:\n{}", lines.join("\n")));

        let body = json!({
            "model": model,
            "temperature": 0.1,
            "messages": [
                { "role": "system", "content": HISTORY_COMPACTION_SYSTEM_PROMPT },
                { "role": "user", "content": user_parts.join("\n\n") }
            ]
        });

        let resp = self
            .client
            .post(api_url)
            .bearer_auth(api_key)
            .json(&body)
            .send()
            .await
            .map_err(|_| ())?;
        if !resp.status().is_success() {
            return Err(());
        }
        let parsed: ChatCompletionResponse = resp.json().await.map_err(|_| ())?;
        let content = parsed
            .choices
            .first()
            .and_then(|c| c.message.content.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or(())?;
        Ok(compact_text(content, MAX_COMPACTED_HISTORY_CHARS))
    }

    pub async fn refine_prompt(&self, input: &PromptRefinementInput) -> String {
        let fallback = deterministic_fallback_refined_prompt(input);
        if fallback.is_empty() {
            return String::new();
        }

        let cfg = self.snapshot_config();
        let Some(api_key) = cfg.api_key.as_deref() else {
            return fallback;
        };

        match self
            .call_refine_prompt_api(&cfg.api_url, api_key, &cfg.model, input)
            .await
        {
            Ok(refined) if !refined.is_empty() => refined,
            _ => fallback,
        }
    }

    async fn call_refine_prompt_api(
        &self,
        api_url: &str,
        api_key: &str,
        model: &str,
        input: &PromptRefinementInput,
    ) -> Result<String, ()> {
        let user_prompt = build_prompt_refinement_user_prompt(input)?;
        let body = json!({
            "model": model,
            "temperature": 0.1,
            "messages": [
                { "role": "system", "content": PROMPT_REFINEMENT_SYSTEM_PROMPT },
                { "role": "user", "content": user_prompt }
            ]
        });

        let resp = self
            .client
            .post(api_url)
            .bearer_auth(api_key)
            .json(&body)
            .send()
            .await
            .map_err(|_| ())?;
        if !resp.status().is_success() {
            return Err(());
        }
        let parsed: ChatCompletionResponse = resp.json().await.map_err(|_| ())?;
        let content = parsed
            .choices
            .first()
            .and_then(|c| c.message.content.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or(())?;
        Ok(content.to_string())
    }
}

fn build_prompt_refinement_user_prompt(input: &PromptRefinementInput) -> Result<String, ()> {
    let mode_line = match &input.mode {
        PromptRefinementMode::Dispatch => {
            "Target mode: Dispatch to the focused Worker. Strip Orchestrator addressing prefixes and target routing framing.".to_string()
        }
        PromptRefinementMode::Skill { skill_name } => {
            format!(
                "Target mode: Skill prompt for '{skill_name}'. Strip skill invocation framing and keep only the prompt arguments for the skill."
            )
        }
        PromptRefinementMode::InlineWorkerCreate => {
            "Target mode: Inline Worker creation prompt. Strip project, model, provider, branch, and Worker naming setup phrasing and keep only the task instructions for the new Worker.".to_string()
        }
    };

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
        return Err(());
    }

    Ok(format!("{mode_line}\n\nDialogue:\n{}", lines.join("\n")))
}

fn normalize_api_key(api_key: Option<String>) -> Option<String> {
    api_key
        .map(|k| k.trim().to_string())
        .filter(|k| !k.is_empty())
}

pub fn build_user_prompt(input: &SummaryInput) -> String {
    let mut parts = Vec::new();
    parts.push(format!("Worker: {}", input.worker_name));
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
                    input.worker_name,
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
                .unwrap_or("Worker needs clarification to proceed.");
            let text = compact_text(q, MAX_FALLBACK_CHARS);
            SummaryResult {
                status: AttentionReason::NeedsInput,
                summary: text.clone(),
                needs_from_user: Some(text),
                used_fallback: true,
            }
        }
        AttentionReason::Completed => {
            let fallback_default = format!("{} completed its turn.", input.worker_name);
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
