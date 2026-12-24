use std::sync::Arc;

use hypersession_core::{
    AppConfig, AttentionReason, Store, SummaryInput, TranscriptExcerpt, TurnSummarizer,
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
