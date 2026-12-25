use std::sync::Arc;

use hypersession_core::{
    AppConfig, AttentionReason, HISTORY_COMPACTION_SYSTEM_PROMPT, MAX_COMPACTED_HISTORY_CHARS,
    OrchestratorMessage, OrchestratorRole, Store, SummaryInput, TranscriptExcerpt, TurnSummarizer,
    VoiceProvider, deterministic_compact_history,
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
        worker_name: "Auth".into(),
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
        "worker_turn_summary"
    );
    assert_eq!(payload["response_format"]["json_schema"]["strict"], true);
    let schema = &payload["response_format"]["json_schema"]["schema"];
    assert_eq!(schema["required"], serde_json::json!(["status", "summary", "needs_from_user"]));
    assert!(payload["messages"][1]["content"]
        .as_str()
        .unwrap()
        .contains("Worker: Auth"));
}

#[tokio::test]
async fn summarizer_falls_back_deterministically_on_missing_key_http_error_bad_json_and_unreachable() {
    let input_failed = SummaryInput {
        worker_name: "Build".into(),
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
        worker_name: "Nav".into(),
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
        worker_name: "Db".into(),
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
            "list_workers ok",
            Some("list_workers"),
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
    assert!(user_content.contains("[Tool] list_workers ok"));
    assert!(user_content.contains("[Orchestrator] Nav is done; Auth needs JWT decision."));
}

#[tokio::test]
async fn summarizer_compact_history_falls_back_deterministically_and_deprioritizes_tool_ok() {
    let messages = vec![
        sample_msg("m1", OrchestratorRole::User, "Check Auth", None, None),
        sample_msg(
            "m2",
            OrchestratorRole::Tool,
            "list_workers ok",
            Some("list_workers"),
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
    assert!(!fb.contains("list_workers ok"));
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
        "list_workers ok",
        Some("list_workers"),
        Some(true),
    )];
    let compact_tool = deterministic_compact_history(None, &tool_only, MAX_COMPACTED_HISTORY_CHARS);
    assert!(compact_tool.contains("T: list_workers ok"));

    // When conversational turns exist, bare "<tool> ok" lines are dropped
    // while enriched tool logs with "(" / ":" context are preserved.
    let mixed_tools = vec![
        sample_msg("u1", OrchestratorRole::User, "Open nav and run grill-me", None, None),
        sample_msg(
            "t1",
            OrchestratorRole::Tool,
            "list_workers ok",
            Some("list_workers"),
            Some(true),
        ),
        sample_msg(
            "t2",
            OrchestratorRole::Tool,
            "dispatch_to_worker(Nav): ok",
            Some("dispatch_to_worker"),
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
    assert!(!compact_mixed.contains("list_workers ok"), "{compact_mixed}");
    assert!(
        compact_mixed.contains("dispatch_to_worker(Nav): ok"),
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
        worker_name: "Nav".into(),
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
