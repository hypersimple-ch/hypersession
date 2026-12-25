use std::sync::Arc;

use hypersession_core::{
    AppConfig, AttentionReason, HISTORY_COMPACTION_SYSTEM_PROMPT, MAX_COMPACTED_HISTORY_CHARS,
    OrchestratorMessage, OrchestratorRole, PROMPT_GATE_SYSTEM_PROMPT,
    PROMPT_REFINEMENT_SYSTEM_PROMPT, PromptAgentContext, PromptDialogueRole,
    PromptDialogueTurn, PromptGateInput, PromptGateOutcome, PromptRefinementInput,
    PromptRefinementMode, Store, SummaryInput,
    TranscriptExcerpt, TurnSummarizer, VoiceProvider, deterministic_compact_history,
    deterministic_fallback_refined_prompt,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

async fn spawn_http_server(
    status_line: &'static str,
    body: String,
) -> (String, Arc<tokio::sync::Mutex<Option<String>>>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let captured = Arc::new(tokio::sync::Mutex::new(None));
    let captured_clone = captured.clone();

    let handle = tokio::spawn(async move {
        if let Ok((mut stream, _)) = listener.accept().await {
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            loop {
                match stream.read(&mut tmp).await {
                    Ok(0) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&tmp[..n]);
                        let s = String::from_utf8_lossy(&buf);
                        if let Some(header_end) = s.find("\r\n\r\n") {
                            let headers = &s[..header_end];
                            let content_len = headers
                                .lines()
                                .find_map(|line| {
                                    let (k, v) = line.split_once(':')?;
                                    if k.eq_ignore_ascii_case("content-length") {
                                        v.trim().parse::<usize>().ok()
                                    } else {
                                        None
                                    }
                                })
                                .unwrap_or(0);
                            if buf.len() >= header_end + 4 + content_len {
                                break;
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
            *captured_clone.lock().await = Some(String::from_utf8_lossy(&buf).into_owned());
            let resp = format!(
                "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            let _ = stream.shutdown().await;
        }
    });

    (format!("http://{addr}/v1/chat/completions"), captured, handle)
}

#[tokio::test]
async fn summarizer_sends_strict_json_schema_and_parses_response() {
    let body = serde_json::json!({
        "choices": [{
            "message": {
                "content": serde_json::json!({
                    "status": "needs_input",
                    "summary": "Auth refactor done; awaiting OAuth callback URL decision.",
                    "needs_from_user": "Pick local or staging callback URL."
                }).to_string()
            }
        }]
    })
    .to_string();

    let (url, captured, handle) = spawn_http_server("200 OK", body).await;
    let summarizer = TurnSummarizer::new(url, Some("sk-test".into()), "gpt-4.1-mini".into());

    let input = SummaryInput {
        agent_name: "Auth".into(),
        reason: AttentionReason::NeedsInput,
        pending_question_text: Some("Which callback URL?".into()),
        error_message: None,
        transcript: vec![TranscriptExcerpt {
            role: "assistant".into(),
            text: "Ready for callback URL.".into(),
        }],
    };

    let result = summarizer.summarize(&input).await;
    handle.await.unwrap();

    assert_eq!(result.status, AttentionReason::NeedsInput);
    assert_eq!(
        result.summary,
        "Auth refactor done; awaiting OAuth callback URL decision."
    );
    assert_eq!(
        result.needs_from_user.as_deref(),
        Some("Pick local or staging callback URL.")
    );
    assert!(!result.used_fallback);

    let raw_req = captured.lock().await.clone().expect("request captured");
    assert!(raw_req.to_ascii_lowercase().contains("authorization: bearer sk-test"));
    let (_, req_body) = raw_req.split_once("\r\n\r\n").unwrap();
    let payload: serde_json::Value = serde_json::from_str(req_body).unwrap();
    assert_eq!(payload["model"], "gpt-4.1-mini");
    assert_eq!(payload["response_format"]["type"], "json_schema");
    assert_eq!(
        payload["response_format"]["json_schema"]["name"],
        "agent_turn_summary"
    );
    assert_eq!(payload["response_format"]["json_schema"]["strict"], true);
    let schema = &payload["response_format"]["json_schema"]["schema"];
    assert_eq!(schema["required"], serde_json::json!(["status", "summary", "needs_from_user"]));
    assert!(payload["messages"][1]["content"]
        .as_str()
        .unwrap()
        .contains("Agent: Auth"));
}

#[tokio::test]
async fn summarizer_falls_back_deterministically_on_missing_key_http_error_bad_json_and_unreachable() {
    let input_failed = SummaryInput {
        agent_name: "Build".into(),
        reason: AttentionReason::Failed,
        pending_question_text: None,
        error_message: Some("cargo   build   failed\nwith exit 101".into()),
        transcript: vec![],
    };
    let unconfigured = TurnSummarizer::new(
        "http://127.0.0.1:1/v1/chat/completions".into(),
        None,
        "gpt-4.1-mini".into(),
    );
    let fb = unconfigured.summarize(&input_failed).await;
    assert!(fb.used_fallback);
    assert_eq!(fb.status, AttentionReason::Failed);
    assert_eq!(fb.summary, "Build failed: cargo build failed with exit 101");
    assert_eq!(
        fb.needs_from_user.as_deref(),
        Some("Check the error and decide whether to retry, adjust instructions, or cancel.")
    );

    let (err_url, _, h1) = spawn_http_server("500 Internal Server Error", "{}".into()).await;
    let http_err = TurnSummarizer::new(err_url, Some("sk-test".into()), "gpt-4.1-mini".into());
    let input_completed = SummaryInput {
        agent_name: "Nav".into(),
        reason: AttentionReason::Completed,
        pending_question_text: None,
        error_message: None,
        transcript: vec![
            TranscriptExcerpt {
                role: "user".into(),
                text: "Update navbar".into(),
            },
            TranscriptExcerpt {
                role: "assistant".into(),
                text: "Updated navbar. Should I also tweak mobile?".into(),
            },
        ],
    };
    let fb2 = http_err.summarize(&input_completed).await;
    h1.await.unwrap();
    assert!(fb2.used_fallback);
    assert_eq!(fb2.status, AttentionReason::Completed);
    assert_eq!(fb2.summary, "Updated navbar. Should I also tweak mobile?");
    assert_eq!(
        fb2.needs_from_user.as_deref(),
        Some("Updated navbar. Should I also tweak mobile?")
    );

    let bad_body = serde_json::json!({
        "choices": [{ "message": { "content": "not json at all" } }]
    })
    .to_string();
    let (bad_url, _, h2) = spawn_http_server("200 OK", bad_body).await;
    let bad_json = TurnSummarizer::new(bad_url, Some("sk-test".into()), "gpt-4.1-mini".into());
    let input_needs = SummaryInput {
        agent_name: "Db".into(),
        reason: AttentionReason::NeedsInput,
        pending_question_text: Some("Run migration now?".into()),
        error_message: None,
        transcript: vec![],
    };
    let fb3 = bad_json.summarize(&input_needs).await;
    h2.await.unwrap();
    assert!(fb3.used_fallback);
    assert_eq!(fb3.status, AttentionReason::NeedsInput);
    assert_eq!(fb3.summary, "Run migration now?");
    assert_eq!(fb3.needs_from_user.as_deref(), Some("Run migration now?"));

    // Unreachable port
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let dead_port = listener.local_addr().unwrap().port();
    drop(listener);
    let dead = TurnSummarizer::new(
        format!("http://127.0.0.1:{dead_port}/v1/chat/completions"),
        Some("sk-test".into()),
        "gpt-4.1-mini".into(),
    );
    let fb4 = dead.summarize(&input_completed).await;
    assert!(fb4.used_fallback);
    assert_eq!(fb4.status, AttentionReason::Completed);

    // Silence unused imports warning check
    let _ = (AppConfig::from_map, Store::open_in_memory);
}

fn sample_msg(
    id: &str,
    role: OrchestratorRole,
    text: &str,
    tool_name: Option<&str>,
    tool_ok: Option<bool>,
) -> OrchestratorMessage {
    OrchestratorMessage {
        id: id.into(),
        role,
        text: text.into(),
        tool_name: tool_name.map(str::to_string),
        tool_ok,
        provider: Some(VoiceProvider::Gemini),
        created_at: "2026-12-25T00:00:00Z".into(),
        updated_at: "2026-12-25T00:00:00Z".into(),
    }
}

#[tokio::test]
async fn summarizer_compacts_conversation_history_via_http_endpoint() {
    let long_response = format!(
        "Decision: keep JWT middleware. Nav updated. {}",
        "detail ".repeat(150)
    );
    let body = serde_json::json!({
        "choices": [{
            "message": {
                "content": long_response
            }
        }]
    })
    .to_string();

    let (url, captured, handle) = spawn_http_server("200 OK", body).await;
    let summarizer = TurnSummarizer::new(url, Some("sk-compact".into()), "gpt-4.1-mini".into());
    let messages = vec![
        sample_msg("m1", OrchestratorRole::User, "How is Nav?", None, None),
        sample_msg(
            "m2",
            OrchestratorRole::Tool,
            "list_agents ok",
            Some("list_agents"),
            Some(true),
        ),
        sample_msg(
            "m3",
            OrchestratorRole::Assistant,
            "Nav is done; Auth needs JWT decision.",
            None,
            None,
        ),
    ];

    let result = summarizer
        .compact_conversation_history(Some("Earlier: kicked off Auth."), &messages)
        .await;
    handle.await.unwrap();

    assert!(result.starts_with("Decision: keep JWT middleware. Nav updated."));
    assert!(result.chars().count() <= MAX_COMPACTED_HISTORY_CHARS);
    assert!(result.ends_with('…'));

    let raw_req = captured.lock().await.clone().expect("request captured");
    assert!(
        raw_req
            .to_ascii_lowercase()
            .contains("authorization: bearer sk-compact")
    );
    let (_, req_body) = raw_req.split_once("\r\n\r\n").unwrap();
    let payload: serde_json::Value = serde_json::from_str(req_body).unwrap();
    assert_eq!(payload["model"], "gpt-4.1-mini");
    assert_eq!(
        payload["messages"][0]["content"],
        HISTORY_COMPACTION_SYSTEM_PROMPT
    );
    let user_content = payload["messages"][1]["content"].as_str().unwrap();
    assert!(user_content.contains("Previous summary:\nEarlier: kicked off Auth."));
    assert!(user_content.contains("[User] How is Nav?"));
    assert!(user_content.contains("[Tool] list_agents ok"));
    assert!(user_content.contains("[Orchestrator] Nav is done; Auth needs JWT decision."));
}

#[tokio::test]
async fn summarizer_compact_history_falls_back_deterministically_and_deprioritizes_tool_ok() {
    let messages = vec![
        sample_msg("m1", OrchestratorRole::User, "Check Auth", None, None),
        sample_msg(
            "m2",
            OrchestratorRole::Tool,
            "list_agents ok",
            Some("list_agents"),
            Some(true),
        ),
        sample_msg(
            "m3",
            OrchestratorRole::Assistant,
            "Auth waiting on OAuth URL.",
            None,
            None,
        ),
    ];

    // Missing API key falls back deterministically and omits bare "<tool> ok".
    let unconfigured = TurnSummarizer::new(
        "http://127.0.0.1:1/v1/chat/completions".into(),
        None,
        "gpt-4.1-mini".into(),
    );
    let fb = unconfigured
        .compact_conversation_history(Some("Init"), &messages)
        .await;
    assert!(fb.contains("Init"));
    assert!(fb.contains("U: Check Auth"));
    assert!(fb.contains("O: Auth waiting on OAuth URL."));
    assert!(!fb.contains("list_agents ok"));
    assert!(fb.chars().count() <= MAX_COMPACTED_HISTORY_CHARS);

    // HTTP 500 error also falls back deterministically.
    let (err_url, _, handle) = spawn_http_server("500 Internal Server Error", "{}".into()).await;
    let http_err = TurnSummarizer::new(err_url, Some("sk-test".into()), "gpt-4.1-mini".into());
    let fb_err = http_err
        .compact_conversation_history(Some("Init"), &messages)
        .await;
    handle.await.unwrap();
    assert_eq!(fb_err, fb);

    // When no conversational turns exist, bare tool lines are retained.
    let tool_only = vec![sample_msg(
        "t1",
        OrchestratorRole::Tool,
        "list_agents ok",
        Some("list_agents"),
        Some(true),
    )];
    let compact_tool = deterministic_compact_history(None, &tool_only, MAX_COMPACTED_HISTORY_CHARS);
    assert!(compact_tool.contains("T: list_agents ok"));

    // When conversational turns exist, bare "<tool> ok" lines are dropped
    // while enriched tool logs with "(" / ":" context are preserved.
    let mixed_tools = vec![
        sample_msg("u1", OrchestratorRole::User, "Open nav and run grill-me", None, None),
        sample_msg(
            "t1",
            OrchestratorRole::Tool,
            "list_agents ok",
            Some("list_agents"),
            Some(true),
        ),
        sample_msg(
            "t2",
            OrchestratorRole::Tool,
            "dispatch_to_agent(Nav): ok",
            Some("dispatch_to_agent"),
            Some(true),
        ),
        sample_msg(
            "t3",
            OrchestratorRole::Tool,
            "call_skill(Nav, grill-me): ok",
            Some("call_skill"),
            Some(true),
        ),
    ];
    let compact_mixed =
        deterministic_compact_history(None, &mixed_tools, MAX_COMPACTED_HISTORY_CHARS);
    assert!(!compact_mixed.contains("list_agents ok"), "{compact_mixed}");
    assert!(
        compact_mixed.contains("dispatch_to_agent(Nav): ok"),
        "{compact_mixed}"
    );
    assert!(
        compact_mixed.contains("call_skill(Nav, grill-me): ok"),
        "{compact_mixed}"
    );

    // Respects max_chars bound even with very long inputs.
    let huge = vec![
        sample_msg("h1", OrchestratorRole::User, &"x".repeat(500), None, None),
        sample_msg(
            "h2",
            OrchestratorRole::Assistant,
            &"y".repeat(500),
            None,
            None,
        ),
    ];
    let bounded =
        deterministic_compact_history(Some(&"p".repeat(600)), &huge, MAX_COMPACTED_HISTORY_CHARS);
    assert!(bounded.chars().count() <= MAX_COMPACTED_HISTORY_CHARS);
}

#[tokio::test]
async fn summarizer_applies_config_and_settings_entries_live_across_clones() {
    use std::collections::HashMap;
    use std::path::PathBuf;

    let body_a = serde_json::json!({
        "choices": [{
            "message": {
                "content": serde_json::json!({
                    "status": "completed",
                    "summary": "From endpoint A.",
                    "needs_from_user": null
                }).to_string()
            }
        }]
    })
    .to_string();
    let body_b = serde_json::json!({
        "choices": [{
            "message": {
                "content": serde_json::json!({
                    "status": "completed",
                    "summary": "From endpoint B.",
                    "needs_from_user": null
                }).to_string()
            }
        }]
    })
    .to_string();
    let body_c = serde_json::json!({
        "choices": [{ "message": { "content": "Compacted on C." } }]
    })
    .to_string();

    let (url_a, cap_a, h_a) = spawn_http_server("200 OK", body_a).await;
    let (url_b, cap_b, h_b) = spawn_http_server("200 OK", body_b).await;
    let (url_c, cap_c, h_c) = spawn_http_server("200 OK", body_c).await;

    let mut cfg = AppConfig::defaults(PathBuf::from("/tmp/s.db"), PathBuf::from("/tmp/s.sock"));
    cfg.summarizer_api_url = url_a;
    cfg.summarizer_api_key = Some("key-a".into());
    cfg.summarizer_model = "model-a".into();

    let summarizer = TurnSummarizer::from_config(&cfg);
    let clone = summarizer.clone();

    let input = SummaryInput {
        agent_name: "Nav".into(),
        reason: AttentionReason::Completed,
        pending_question_text: None,
        error_message: None,
        transcript: vec![TranscriptExcerpt {
            role: "assistant".into(),
            text: "Done.".into(),
        }],
    };

    let res_a = clone.summarize(&input).await;
    h_a.await.unwrap();
    assert!(!res_a.used_fallback);
    assert_eq!(res_a.summary, "From endpoint A.");
    let req_a = cap_a.lock().await.clone().unwrap();
    assert!(req_a.to_ascii_lowercase().contains("authorization: bearer key-a"));
    assert!(req_a.contains("\"model\":\"model-a\""));

    // apply_config updates live endpoint, key, and model across clones.
    cfg.summarizer_api_url = url_b;
    cfg.summarizer_api_key = Some("key-b".into());
    cfg.summarizer_model = "model-b".into();
    summarizer.apply_config(&cfg);

    let res_b = clone.summarize(&input).await;
    h_b.await.unwrap();
    assert!(!res_b.used_fallback);
    assert_eq!(res_b.summary, "From endpoint B.");
    let req_b = cap_b.lock().await.clone().unwrap();
    assert!(req_b.to_ascii_lowercase().contains("authorization: bearer key-b"));
    assert!(req_b.contains("\"model\":\"model-b\""));

    // Empty settings entries are a no-op.
    summarizer.apply_settings_entries(&HashMap::new());

    // apply_settings_entries updates live config used by history compaction.
    let mut entries: HashMap<String, Option<String>> = HashMap::new();
    entries.insert("summarizer_api_url".into(), Some(url_c.clone()));
    entries.insert("summarizer_api_key".into(), Some("key-c".into()));
    entries.insert("summarizer_model".into(), Some("model-c".into()));
    summarizer.apply_settings_entries(&entries);

    let messages = vec![sample_msg("m1", OrchestratorRole::User, "Status?", None, None)];
    let compacted = clone.compact_conversation_history(None, &messages).await;
    h_c.await.unwrap();
    assert_eq!(compacted, "Compacted on C.");
    let req_c = cap_c.lock().await.clone().unwrap();
    assert!(req_c.to_ascii_lowercase().contains("authorization: bearer key-c"));
    assert!(req_c.contains("\"model\":\"model-c\""));

    // Clearing summarizer_api_key on a custom endpoint falls back cleanly without leaking provider keys.
    let mut cleared: HashMap<String, Option<String>> = HashMap::new();
    cleared.insert("summarizer_api_url".into(), Some(url_c));
    cleared.insert("summarizer_api_key".into(), None);
    cleared.insert("gemini_api_key".into(), Some("gm-leak-check".into()));
    cleared.insert("openai_api_key".into(), Some("oa-leak-check".into()));
    summarizer.apply_settings_entries(&cleared);

    let fb = clone.summarize(&input).await;
    assert!(fb.used_fallback);
}

#[tokio::test]
async fn summarizer_apply_settings_entries_ignores_invalid_unrelated_fields() {
    use std::collections::HashMap;

    let body = serde_json::json!({
        "choices": [{
            "message": {
                "content": serde_json::json!({
                    "status": "completed",
                    "summary": "Refreshed despite invalid voice_speed.",
                    "needs_from_user": null
                }).to_string()
            }
        }]
    })
    .to_string();
    let (url, cap, handle) = spawn_http_server("200 OK", body).await;

    let summarizer = TurnSummarizer::new(
        "http://127.0.0.1:1/v1/chat/completions".into(),
        None,
        "old-model".into(),
    );
    let mut entries: HashMap<String, Option<String>> = HashMap::new();
    entries.insert("voice_speed".into(), Some("oops".into()));
    entries.insert("voice_provider".into(), Some("invalid-provider".into()));
    entries.insert("summarizer_api_url".into(), Some(url));
    entries.insert("summarizer_api_key".into(), Some("key-fresh".into()));
    entries.insert("summarizer_model".into(), Some("model-fresh".into()));
    summarizer.apply_settings_entries(&entries);

    let input = SummaryInput {
        agent_name: "Nav".into(),
        reason: AttentionReason::Completed,
        pending_question_text: None,
        error_message: None,
        transcript: vec![TranscriptExcerpt {
            role: "assistant".into(),
            text: "Done.".into(),
        }],
    };
    let res = summarizer.summarize(&input).await;
    assert!(
        !res.used_fallback,
        "summarizer must refresh even when unrelated settings are invalid"
    );
    handle.await.unwrap();
    assert_eq!(res.summary, "Refreshed despite invalid voice_speed.");
    let req = cap.lock().await.clone().expect("request captured");
    assert!(
        req.to_ascii_lowercase()
            .contains("authorization: bearer key-fresh")
    );
    assert!(req.contains("\"model\":\"model-fresh\""));
}

#[tokio::test]
async fn refine_prompt_sends_system_prompt_modes_dialogue_and_preserves_long_output() {
    let sys_lower = PROMPT_REFINEMENT_SYSTEM_PROMPT.to_ascii_lowercase();
    for needle in [
        "self-contained",
        "original language",
        "never translate",
        "domain terms",
        "identifiers",
        "constraints",
        "hint",
        "fillers",
        "repetitions",
        "without inventing",
        "orchestrator chatter",
        "project",
        "model",
        "provider",
        "branch",
        "target skill",
        "example 1:",
        "example 2:",
    ] {
        assert!(
            sys_lower.contains(needle),
            "PROMPT_REFINEMENT_SYSTEM_PROMPT missing '{needle}': {PROMPT_REFINEMENT_SYSTEM_PROMPT}"
        );
    }

    let long_refined = format!(
        "Refactor `compute_backoff_ms` in `crates/voice/src/reconnect.rs` to keep jitter bounded at 250ms while preserving exponential growth. Constraints: keep `DEFAULT_IDLE_SLEEP_MS` untouched and add a regression test for zero retries. {}",
        "Keep symbol names and domain hints intact. ".repeat(10)
    );
    assert!(
        long_refined.chars().count() > 320,
        "test output must exceed MAX_SUMMARY_CHARS (320)"
    );

    let dialogue = vec![
        PromptDialogueTurn {
            role: PromptDialogueRole::User,
            text: "Euh dis lui de refactorer compute_backoff_ms dans reconnect.rs".into(),
        },
        PromptDialogueTurn {
            role: PromptDialogueRole::Orchestrator,
            text: "Tu veux garder le jitter borné à 250ms ?".into(),
        },
        PromptDialogueTurn {
            role: PromptDialogueRole::User,
            text: "Oui, et ne touche pas à DEFAULT_IDLE_SLEEP_MS, ajoute un test pour zero retries.".into(),
        },
    ];

    let mut non_skill_user_prompts = Vec::new();
    for (mode, expected_prefix) in [
        (PromptRefinementMode::Dispatch, "Dialogue:\n"),
        (
            PromptRefinementMode::Skill {
                skill_name: "grill-me".into(),
            },
            "Target skill: grill-me\n\nDialogue:\n",
        ),
        (PromptRefinementMode::InlineAgentCreate, "Dialogue:\n"),
    ] {
        let is_skill = matches!(mode, PromptRefinementMode::Skill { .. });
        let body = serde_json::json!({
            "choices": [{
                "message": { "content": long_refined }
            }]
        })
        .to_string();
        let (url, captured, handle) = spawn_http_server("200 OK", body).await;
        let summarizer =
            TurnSummarizer::new(url, Some("sk-refine".into()), "gemini-3.5-flash-lite".into());

        let input = PromptRefinementInput {
            mode,
            dialogue: dialogue.clone(),
        };

        let result = summarizer.refine_prompt(&input).await;
        handle.await.unwrap();

        assert_eq!(result, long_refined.trim());
        assert!(
            result.chars().count() > 320,
            "refined prompt must not be truncated to MAX_SUMMARY_CHARS"
        );

        let raw_req = captured.lock().await.clone().expect("request captured");
        assert!(
            raw_req
                .to_ascii_lowercase()
                .contains("authorization: bearer sk-refine")
        );
        let (_, req_body) = raw_req.split_once("\r\n\r\n").unwrap();
        let payload: serde_json::Value = serde_json::from_str(req_body).unwrap();
        assert_eq!(payload["model"], "gemini-3.5-flash-lite");
        assert_eq!(payload["reasoning_effort"], "low");
        assert_eq!(
            payload["messages"][0]["content"],
            PROMPT_REFINEMENT_SYSTEM_PROMPT
        );
        let user_content = payload["messages"][1]["content"].as_str().unwrap();
        assert!(
            user_content.starts_with(expected_prefix),
            "expected user prompt to start with '{expected_prefix}': {user_content}"
        );
        assert!(user_content.contains("compute_backoff_ms"));
        assert!(user_content.contains("Tu veux garder le jitter borné à 250ms ?"));
        assert!(user_content.contains("DEFAULT_IDLE_SLEEP_MS"));
        assert!(
            user_content.find("compute_backoff_ms").unwrap()
                < user_content.find("Tu veux garder").unwrap()
                && user_content.find("Tu veux garder").unwrap()
                    < user_content.find("DEFAULT_IDLE_SLEEP_MS").unwrap(),
            "dialogue turns must stay ordered: {user_content}"
        );
        if !is_skill {
            non_skill_user_prompts.push(user_content.to_string());
        }
    }

    assert_eq!(non_skill_user_prompts.len(), 2);
    assert_eq!(
        non_skill_user_prompts[0], non_skill_user_prompts[1],
        "Dispatch and InlineAgentCreate must send the exact same user prompt"
    );

    // Non-reasoning OpenAI fallback models must omit reasoning_effort.
    let body = serde_json::json!({
        "choices": [{ "message": { "content": "Fix reconnect.rs." } }]
    })
    .to_string();
    let (url, captured, handle) = spawn_http_server("200 OK", body).await;
    let openai_summarizer =
        TurnSummarizer::new(url, Some("sk-openai".into()), "gpt-4.1-mini".into());
    let _ = openai_summarizer
        .refine_prompt(&PromptRefinementInput {
            mode: PromptRefinementMode::Dispatch,
            dialogue,
        })
        .await;
    handle.await.unwrap();
    let raw_req = captured.lock().await.clone().expect("request captured");
    let (_, req_body) = raw_req.split_once("\r\n\r\n").unwrap();
    let payload: serde_json::Value = serde_json::from_str(req_body).unwrap();
    assert!(
        payload.get("reasoning_effort").is_none(),
        "gpt-4.1-mini must omit reasoning_effort: {payload}"
    );
}

#[tokio::test]
async fn refine_prompt_falls_back_deterministically_to_user_turns_only_without_truncation() {
    use std::time::Duration;

    let long_user_tail = "preserve_this_constraint_".repeat(18);
    let input = PromptRefinementInput {
        mode: PromptRefinementMode::Dispatch,
        dialogue: vec![
            PromptDialogueTurn {
                role: PromptDialogueRole::User,
                text: "  Fix   reconnect.rs\n\twith bounded jitter  ".into(),
            },
            PromptDialogueTurn {
                role: PromptDialogueRole::Orchestrator,
                text: "Should I keep DEFAULT_IDLE_SLEEP_MS unchanged?".into(),
            },
            PromptDialogueTurn {
                role: PromptDialogueRole::User,
                text: format!("Yes,   and keep {long_user_tail}"),
            },
        ],
    };

    let expected = format!("Fix reconnect.rs with bounded jitter Yes, and keep {long_user_tail}");
    assert!(expected.chars().count() > 320);
    assert_eq!(deterministic_fallback_refined_prompt(&input), expected);

    // Missing API key.
    let no_key = TurnSummarizer::new(
        "http://127.0.0.1:1/v1/chat/completions".into(),
        None,
        "gemini-3.5-flash-lite".into(),
    );
    assert_eq!(no_key.refine_prompt(&input).await, expected);

    // HTTP 500.
    let (err_url, _, h_err) = spawn_http_server("500 Internal Server Error", "{}".into()).await;
    let http_err = TurnSummarizer::new(err_url, Some("sk-test".into()), "gemini-3.5-flash-lite".into());
    assert_eq!(http_err.refine_prompt(&input).await, expected);
    h_err.await.unwrap();

    // Empty content response.
    let empty_body = serde_json::json!({
        "choices": [{ "message": { "content": "   " } }]
    })
    .to_string();
    let (empty_url, _, h_empty) = spawn_http_server("200 OK", empty_body).await;
    let empty_resp =
        TurnSummarizer::new(empty_url, Some("sk-test".into()), "gemini-3.5-flash-lite".into());
    assert_eq!(empty_resp.refine_prompt(&input).await, expected);
    h_empty.await.unwrap();

    // Timeout.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let slow_server = tokio::spawn(async move {
        if let Ok((_stream, _)) = listener.accept().await {
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
    });
    let timed_out = TurnSummarizer::new(
        format!("http://{addr}/v1/chat/completions"),
        Some("sk-test".into()),
        "gemini-3.5-flash-lite".into(),
    )
    .with_timeout(Duration::from_millis(50));
    assert_eq!(timed_out.refine_prompt(&input).await, expected);
    let _ = slow_server.await;

    // Orchestrator-only or empty dialogue returns empty string without hitting HTTP.
    let orch_only = PromptRefinementInput {
        mode: PromptRefinementMode::Dispatch,
        dialogue: vec![PromptDialogueTurn {
            role: PromptDialogueRole::Orchestrator,
            text: "Ready when you are.".into(),
        }],
    };
    assert_eq!(deterministic_fallback_refined_prompt(&orch_only), "");
    assert_eq!(no_key.refine_prompt(&orch_only).await, "");
}

async fn spawn_gated_http_server(
    status_line: &'static str,
    body: String,
) -> (
    String,
    tokio::sync::oneshot::Receiver<()>,
    tokio::sync::oneshot::Sender<()>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (accepted_tx, accepted_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = tokio::sync::oneshot::channel();

    let handle = tokio::spawn(async move {
        if let Ok((mut stream, _)) = listener.accept().await {
            let mut buf = Vec::new();
            let mut tmp = [0u8; 4096];
            loop {
                match stream.read(&mut tmp).await {
                    Ok(0) => break,
                    Ok(n) => {
                        buf.extend_from_slice(&tmp[..n]);
                        let s = String::from_utf8_lossy(&buf);
                        if let Some(header_end) = s.find("\r\n\r\n") {
                            let content_len = s[..header_end]
                                .lines()
                                .find_map(|line| {
                                    let (k, v) = line.split_once(':')?;
                                    if k.eq_ignore_ascii_case("content-length") {
                                        v.trim().parse::<usize>().ok()
                                    } else {
                                        None
                                    }
                                })
                                .unwrap_or(0);
                            if buf.len() >= header_end + 4 + content_len {
                                break;
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
            let _ = accepted_tx.send(());
            let _ = release_rx.await;
            let resp = format!(
                "HTTP/1.1 {status_line}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            let _ = stream.shutdown().await;
        }
    });

    (
        format!("http://{addr}/v1/chat/completions"),
        accepted_rx,
        release_tx,
        handle,
    )
}

#[tokio::test]
async fn summarizer_state_tracks_config_working_success_error_and_cancellation() {
    use hypersession_core::SummarizerState;
    use std::collections::HashMap;

    let refine_input = PromptRefinementInput {
        mode: PromptRefinementMode::Dispatch,
        dialogue: vec![PromptDialogueTurn {
            role: PromptDialogueRole::User,
            text: "Fix the failing test.".into(),
        }],
    };
    let ok_body = serde_json::json!({
        "choices": [{
            "message": { "content": "Fix the failing test." }
        }]
    })
    .to_string();

    // Unconfigured starts Down and stays Down on fallback calls.
    let summarizer = TurnSummarizer::new(
        "http://127.0.0.1:1/v1/chat/completions".into(),
        None,
        "gemini-3.5-flash-lite".into(),
    );
    let mut rx = summarizer.subscribe_state();
    assert_eq!(summarizer.state(), SummarizerState::Down);
    assert_eq!(summarizer.refine_prompt(&refine_input).await, "Fix the failing test.");
    assert_eq!(summarizer.state(), SummarizerState::Down);

    // Configuring a key transitions Down -> Up.
    let (ok_url, ok_accepted, ok_release, ok_server) =
        spawn_gated_http_server("200 OK", ok_body.clone()).await;
    let mut cfg = AppConfig::defaults(
        std::path::PathBuf::from("/tmp/hs.db"),
        std::path::PathBuf::from("/tmp/hs.sock"),
    );
    cfg.summarizer_api_url = ok_url;
    cfg.summarizer_api_key = Some("sk-ok".into());
    summarizer.apply_config(&cfg);
    assert_eq!(summarizer.state(), SummarizerState::Up);
    assert_eq!(*rx.borrow_and_update(), SummarizerState::Up);

    // 200 OK: Up -> Working -> Up.
    let sum_clone = summarizer.clone();
    let input_clone = refine_input.clone();
    let req_task = tokio::spawn(async move { sum_clone.refine_prompt(&input_clone).await });
    ok_accepted.await.unwrap();
    assert_eq!(summarizer.state(), SummarizerState::Working);
    let _ = ok_release.send(());
    assert_eq!(req_task.await.unwrap(), "Fix the failing test.");
    ok_server.await.unwrap();
    assert_eq!(summarizer.state(), SummarizerState::Up);

    // 500 error: Up -> Working -> Error.
    let (err_url, err_accepted, err_release, err_server) =
        spawn_gated_http_server("500 Internal Server Error", "{}".into()).await;
    let mut err_entries = HashMap::new();
    err_entries.insert("summarizer_api_url".into(), Some(err_url));
    err_entries.insert("summarizer_api_key".into(), Some("sk-err".into()));
    summarizer.apply_settings_entries(&err_entries);
    assert_eq!(summarizer.state(), SummarizerState::Up);

    let sum_clone = summarizer.clone();
    let input_clone = refine_input.clone();
    let err_task = tokio::spawn(async move { sum_clone.refine_prompt(&input_clone).await });
    err_accepted.await.unwrap();
    assert_eq!(summarizer.state(), SummarizerState::Working);
    let _ = err_release.send(());
    let _ = err_task.await.unwrap();
    err_server.await.unwrap();
    assert_eq!(summarizer.state(), SummarizerState::Error);

    // Reapplying config clears Error back to Up.
    let (cancel_url, cancel_accepted, cancel_release, cancel_server) =
        spawn_gated_http_server("200 OK", ok_body).await;
    cfg.summarizer_api_url = cancel_url;
    cfg.summarizer_api_key = Some("sk-cancel".into());
    summarizer.apply_config(&cfg);
    assert_eq!(summarizer.state(), SummarizerState::Up);

    // Dropping an in-flight request mid-flight returns Working -> Up (not stuck in Working).
    let sum_clone = summarizer.clone();
    let input_clone = refine_input.clone();
    let cancel_task = tokio::spawn(async move { sum_clone.refine_prompt(&input_clone).await });
    cancel_accepted.await.unwrap();
    assert_eq!(summarizer.state(), SummarizerState::Working);
    cancel_task.abort();
    let _ = cancel_task.await;
    let _ = cancel_release.send(());
    let _ = cancel_server.await;
    assert_eq!(summarizer.state(), SummarizerState::Up);

    // Clearing the API key transitions Up -> Down.
    let mut cleared = HashMap::new();
    cleared.insert("summarizer_api_url".into(), Some("https://custom.invalid/v1".into()));
    cleared.insert("summarizer_api_key".into(), None);
    summarizer.apply_settings_entries(&cleared);
    assert_eq!(summarizer.state(), SummarizerState::Down);
}

#[tokio::test]
async fn evaluate_prompt_gate_sends_strict_json_schema_and_parses_outcomes() {
    let sys_lower = PROMPT_GATE_SYSTEM_PROMPT.to_ascii_lowercase();
    for needle in [
        "orchestrator_draft",
        "original language",
        "technical",
        "exploratory",
        "high-level",
        "needs_clarification",
    ] {
        assert!(
            sys_lower.contains(needle),
            "PROMPT_GATE_SYSTEM_PROMPT missing '{needle}'"
        );
    }

    let sample_input = PromptGateInput {
        mode: PromptRefinementMode::Dispatch,
        orchestrator_draft: Some("Refactor retry logic in reconnect.rs".into()),
        target_agent: Some(PromptAgentContext {
            name: "Auth".into(),
            status: "idle".into(),
            branch_name: Some("feat/auth".into()),
            last_summary: Some("JWT tests green".into()),
            needs_from_user: Some("Clarify retry cap".into()),
        }),
        dialogue: vec![
            PromptDialogueTurn {
                role: PromptDialogueRole::User,
                text: "What was Auth doing?".into(),
            },
            PromptDialogueTurn {
                role: PromptDialogueRole::Orchestrator,
                text: "JWT tests are green.".into(),
            },
            PromptDialogueTurn {
                role: PromptDialogueRole::User,
                text: "Okay refactor retry logic in reconnect.rs".into(),
            },
        ],
        allow_clarification: true,
        clarification_round: 0,
        max_clarification_rounds: 2,
    };

    // 1. Ready outcome + verify strict JSON schema request payload.
    let ready_body = serde_json::json!({
        "choices": [{
            "message": {
                "content": serde_json::json!({
                    "outcome": "ready",
                    "prompt": "Refactor the retry logic in reconnect.rs keeping existing backoff behavior.",
                    "question": null,
                    "default_suggestion": null
                }).to_string()
            }
        }]
    })
    .to_string();
    let (url, captured, handle) = spawn_http_server("200 OK", ready_body).await;
    let summarizer =
        TurnSummarizer::new(url, Some("sk-gate".into()), "gemini-3.5-flash-lite".into());
    let outcome = summarizer.evaluate_prompt_gate(&sample_input).await;
    handle.await.unwrap();

    assert_eq!(
        outcome,
        PromptGateOutcome::Ready {
            prompt: "Refactor the retry logic in reconnect.rs keeping existing backoff behavior."
                .into()
        }
    );

    let raw_req = captured.lock().await.clone().expect("request captured");
    let (_, req_body) = raw_req.split_once("\r\n\r\n").unwrap();
    let payload: serde_json::Value = serde_json::from_str(req_body).unwrap();
    assert_eq!(payload["model"], "gemini-3.5-flash-lite");
    assert_eq!(payload["reasoning_effort"], "low");
    assert_eq!(payload["response_format"]["type"], "json_schema");
    assert_eq!(
        payload["response_format"]["json_schema"]["name"],
        "prompt_sufficiency_gate"
    );
    assert_eq!(payload["response_format"]["json_schema"]["strict"], true);
    let schema = &payload["response_format"]["json_schema"]["schema"];
    assert_eq!(schema["additionalProperties"], false);
    assert_eq!(
        schema["properties"]["outcome"]["enum"],
        serde_json::json!(["ready", "needs_clarification"])
    );
    let user_content = payload["messages"][1]["content"].as_str().unwrap();
    assert!(user_content.contains("Refactor retry logic in reconnect.rs"));
    assert!(user_content.contains("Auth"));
    assert!(user_content.contains("feat/auth"));
    assert!(user_content.contains("JWT tests green"));
    assert!(user_content.contains("Clarify retry cap"));
    assert!(user_content.contains("allow_clarification: true"));
    assert!(user_content.contains("clarification_round: 0 / 2"));

    // 2. NeedsClarification outcome.
    let clarify_body = serde_json::json!({
        "choices": [{
            "message": {
                "content": serde_json::json!({
                    "outcome": "needs_clarification",
                    "prompt": null,
                    "question": "Should retries use a fixed delay or exponential backoff?",
                    "default_suggestion": "Exponential backoff capped at 250ms."
                }).to_string()
            }
        }]
    })
    .to_string();
    let (url, _, handle) = spawn_http_server("200 OK", clarify_body).await;
    let summarizer =
        TurnSummarizer::new(url, Some("sk-gate".into()), "gemini-3.5-flash-lite".into());
    let outcome = summarizer.evaluate_prompt_gate(&sample_input).await;
    handle.await.unwrap();
    assert_eq!(
        outcome,
        PromptGateOutcome::NeedsClarification {
            question: "Should retries use a fixed delay or exponential backoff?".into(),
            default_suggestion: Some("Exponential backoff capped at 250ms.".into()),
        }
    );

    // 3. When allow_clarification is false, NeedsClarification from LLM is coerced to Ready.
    let forced_body = serde_json::json!({
        "choices": [{
            "message": {
                "content": serde_json::json!({
                    "outcome": "needs_clarification",
                    "prompt": null,
                    "question": "Should I still ask?",
                    "default_suggestion": "No."
                }).to_string()
            }
        }]
    })
    .to_string();
    let (url, captured, handle) = spawn_http_server("200 OK", forced_body).await;
    let summarizer =
        TurnSummarizer::new(url, Some("sk-gate".into()), "gemini-3.5-flash-lite".into());
    let mut no_clarify = sample_input.clone();
    no_clarify.allow_clarification = false;
    let outcome = summarizer.evaluate_prompt_gate(&no_clarify).await;
    handle.await.unwrap();
    assert_eq!(
        outcome,
        PromptGateOutcome::Ready {
            prompt: "Refactor retry logic in reconnect.rs".into()
        }
    );
    let raw_req = captured.lock().await.clone().expect("request captured");
    let (_, req_body) = raw_req.split_once("\r\n\r\n").unwrap();
    let payload: serde_json::Value = serde_json::from_str(req_body).unwrap();
    let user_content = payload["messages"][1]["content"].as_str().unwrap();
    assert!(user_content.contains("allow_clarification: false"));

    // 4. When clarification_round >= max_clarification_rounds, NeedsClarification is coerced to Ready
    //    even if allow_clarification is true.
    let round_cap_body = serde_json::json!({
        "choices": [{
            "message": {
                "content": serde_json::json!({
                    "outcome": "needs_clarification",
                    "prompt": null,
                    "question": "One more question past the cap?",
                    "default_suggestion": "No."
                }).to_string()
            }
        }]
    })
    .to_string();
    let (url, _, handle) = spawn_http_server("200 OK", round_cap_body).await;
    let summarizer =
        TurnSummarizer::new(url, Some("sk-gate".into()), "gemini-3.5-flash-lite".into());
    let mut at_cap = sample_input.clone();
    at_cap.allow_clarification = true;
    at_cap.clarification_round = 2;
    at_cap.max_clarification_rounds = 2;
    let outcome = summarizer.evaluate_prompt_gate(&at_cap).await;
    handle.await.unwrap();
    assert_eq!(
        outcome,
        PromptGateOutcome::Ready {
            prompt: "Refactor retry logic in reconnect.rs".into()
        }
    );
}

#[tokio::test]
async fn evaluate_prompt_gate_fails_open_preferring_draft_then_user_dialogue() {
    use std::time::Duration;

    let input_with_draft = PromptGateInput {
        mode: PromptRefinementMode::Dispatch,
        orchestrator_draft: Some("Fix reconnect backoff cap".into()),
        target_agent: None,
        dialogue: vec![
            PromptDialogueTurn {
                role: PromptDialogueRole::User,
                text: "Exploratory question before task".into(),
            },
            PromptDialogueTurn {
                role: PromptDialogueRole::Orchestrator,
                text: "Chatter".into(),
            },
        ],
        allow_clarification: true,
        clarification_round: 0,
        max_clarification_rounds: 2,
    };

    // Missing API key prefers non-empty orchestrator_draft.
    let no_key = TurnSummarizer::new(
        "http://127.0.0.1:1/v1/chat/completions".into(),
        None,
        "gemini-3.5-flash-lite".into(),
    );
    assert_eq!(
        no_key.evaluate_prompt_gate(&input_with_draft).await,
        PromptGateOutcome::Ready {
            prompt: "Fix reconnect backoff cap".into()
        }
    );

    // HTTP 500.
    let (url, _, handle) = spawn_http_server("500 Internal Server Error", "{}".into()).await;
    let s = TurnSummarizer::new(url, Some("sk-test".into()), "gemini-3.5-flash-lite".into());
    assert_eq!(
        s.evaluate_prompt_gate(&input_with_draft).await,
        PromptGateOutcome::Ready {
            prompt: "Fix reconnect backoff cap".into()
        }
    );
    handle.await.unwrap();

    // Invalid JSON.
    let bad_body = serde_json::json!({
        "choices": [{ "message": { "content": "not json" } }]
    })
    .to_string();
    let (url, _, handle) = spawn_http_server("200 OK", bad_body).await;
    let s = TurnSummarizer::new(url, Some("sk-test".into()), "gemini-3.5-flash-lite".into());
    assert_eq!(
        s.evaluate_prompt_gate(&input_with_draft).await,
        PromptGateOutcome::Ready {
            prompt: "Fix reconnect backoff cap".into()
        }
    );
    handle.await.unwrap();

    // Empty JSON content.
    let empty_body = serde_json::json!({
        "choices": [{ "message": { "content": "" } }]
    })
    .to_string();
    let (url, _, handle) = spawn_http_server("200 OK", empty_body).await;
    let s = TurnSummarizer::new(url, Some("sk-test".into()), "gemini-3.5-flash-lite".into());
    assert_eq!(
        s.evaluate_prompt_gate(&input_with_draft).await,
        PromptGateOutcome::Ready {
            prompt: "Fix reconnect backoff cap".into()
        }
    );
    handle.await.unwrap();

    // Timeout.
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let h_to = tokio::spawn(async move {
        let (_stream, _) = listener.accept().await.unwrap();
        tokio::time::sleep(Duration::from_millis(200)).await;
    });
    let timed_out = TurnSummarizer::new(
        format!("http://{addr}/v1/chat/completions"),
        Some("sk-test".into()),
        "gemini-3.5-flash-lite".into(),
    )
    .with_timeout(Duration::from_millis(50));
    assert_eq!(
        timed_out.evaluate_prompt_gate(&input_with_draft).await,
        PromptGateOutcome::Ready {
            prompt: "Fix reconnect backoff cap".into()
        }
    );
    h_to.await.unwrap();

    // Blank draft falls back to joined User dialogue turns only.
    let mut input_no_draft = input_with_draft.clone();
    input_no_draft.orchestrator_draft = Some("   ".into());
    assert_eq!(
        no_key.evaluate_prompt_gate(&input_no_draft).await,
        PromptGateOutcome::Ready {
            prompt: "Exploratory question before task".into()
        }
    );
}
