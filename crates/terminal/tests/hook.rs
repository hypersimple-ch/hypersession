use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hypersession_core::{CtlRequest, CtlResponse, AgentEvent};
use hypersession_terminal::{
    HookEnv, handle_agy_hook, parse_ask_question_payload,
};
use serde_json::json;

fn write_proc(proc_root: &Path, pid: u32, ppid: u32, comm: &str, state: char, start_time: u64) {
    let dir = proc_root.join(pid.to_string());
    std::fs::create_dir_all(&dir).unwrap();
    let mut fields: Vec<String> = vec![state.to_string(), ppid.to_string()];
    for _ in 2..19 {
        fields.push("0".to_string());
    }
    fields.push(start_time.to_string());
    fields.push("0".to_string());
    std::fs::write(
        dir.join("stat"),
        format!("{pid} ({comm}) {}", fields.join(" ")),
    )
    .unwrap();
}

fn spawn_fake_ctl_server(socket_path: &Path) -> (Arc<Mutex<Vec<AgentEvent>>>, std::thread::JoinHandle<()>) {
    let listener = UnixListener::bind(socket_path).unwrap();
    listener.set_nonblocking(false).unwrap();
    let received = Arc::new(Mutex::new(Vec::new()));
    let received_clone = received.clone();

    let handle = std::thread::spawn(move || {
        // Accept up to 8 connections quickly during the test, with short read timeouts.
        for stream in listener.incoming().take(8) {
            let Ok(mut stream) = stream else { break };
            let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
            let mut line = String::new();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            if reader.read_line(&mut line).is_ok() && !line.trim().is_empty() {
                if let Ok(CtlRequest::AgentEvent { event }) = serde_json::from_str(line.trim()) {
                    received_clone.lock().unwrap().push(event);
                }
                let ack = serde_json::to_string(&CtlResponse::Ok {
                    message: Some("ok".into()),
                    status: None,
                })
                .unwrap();
                let _ = writeln!(stream, "{ack}");
                let _ = stream.flush();
            }
        }
    });

    (received, handle)
}

#[test]
fn parse_ask_question_supports_both_array_and_json_encoded_string() {
    let array_input = json!({
        "questions": [{
            "question": "Pick a DB?",
            "is_multi_select": false,
            "options": ["SQLite", "Postgres"]
        }]
    });
    let q1 = parse_ask_question_payload(Some(&array_input), Some("req-1"));
    assert_eq!(q1.request_id, "req-1");
    assert_eq!(q1.question, "Pick a DB?");
    assert!(!q1.multi_select);
    assert_eq!(q1.options.len(), 2);
    assert_eq!(q1.options[0].label, "SQLite");
    assert_eq!(q1.options[1].label, "Postgres");

    let string_input = json!({
        "questions": "[{\"is_multi_select\":true,\"options\":[\"(Recommended) Yes\",\"No\"],\"question\":\"Clean untracked?\"}]"
    });
    let q2 = parse_ask_question_payload(Some(&string_input), Some("req-2"));
    assert_eq!(q2.request_id, "req-2");
    assert_eq!(q2.question, "Clean untracked?");
    assert!(q2.multi_select);
    assert_eq!(q2.options.len(), 2);
    assert_eq!(q2.options[0].label, "(Recommended) Yes");
}

#[test]
fn hook_updates_descriptor_filters_subagents_and_posts_to_daemon_or_offline() {
    let tmp = tempfile::tempdir().unwrap();
    let agents_dir = tmp.path().join("agents");
    let proc_root = tmp.path().join("proc");
    let sock_path = tmp.path().join("hs.sock");

    write_proc(&proc_root, 500, 1, "agy", 'S', 12345);
    write_proc(&proc_root, 501, 500, "hypersession", 'R', 12350);

    // First test with daemon OFFLINE: must still allow and write descriptor
    let offline_env = HookEnv {
        agents_dir: agents_dir.clone(),
        daemon_socket: sock_path.clone(),
        proc_root: proc_root.clone(),
        kitty_socket: Some("unix:/tmp/kitty-1".into()),
        kitty_window_id: Some(7),
        kitty_bin: "/nonexistent/kitty".into(),
        start_pid: 501,
        socket_timeout: Duration::from_millis(50),
        kitty_timeout: Duration::from_millis(50),
        agy_summaries_db_path: None,
    };

    let pre_json = json!({
        "hookEventName": "PreToolUse",
        "conversationId": "conv-primary",
        "cwd": "/tmp/my-repo",
        "tool_name": "ask_question",
        "tool_input": {
            "questions": "[{\"question\":\"Ship it?\",\"options\":[\"Yes\",\"No\"]}]"
        }
    })
    .to_string();

    assert_eq!(handle_agy_hook(&pre_json, &offline_env), "{\"decision\":\"allow\"}");
    let desc_raw = std::fs::read_to_string(agents_dir.join("500.json")).unwrap();
    let desc: serde_json::Value = serde_json::from_str(&desc_raw).unwrap();
    assert_eq!(desc["pid"], 500);
    assert_eq!(desc["session_id"], "conv-primary");
    assert_eq!(desc["state"], "waiting");

    // Foreign subagent conversation must be ignored (no descriptor overwrite, allow returned)
    let subagent_json = json!({
        "hookEventName": "PreToolUse",
        "conversationId": "conv-subagent",
        "cwd": "/tmp/other",
        "tool_name": "ask_question"
    })
    .to_string();
    assert_eq!(handle_agy_hook(&subagent_json, &offline_env), "{\"decision\":\"allow\"}");
    let desc_after: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(agents_dir.join("500.json")).unwrap())
            .unwrap();
    assert_eq!(desc_after["session_id"], "conv-primary");

    // Now start fake daemon socket and verify PostToolUse + Stop events arrive
    let (received, _server) = spawn_fake_ctl_server(&sock_path);

    // Fake kitty script enforcing 3-flag invariant (os=true, tab=false, win=true -> unfocused!)
    let fake_kitty = tmp.path().join("fake-kitty");
    std::fs::write(
        &fake_kitty,
        "#!/bin/sh\ncat <<'EOF'\n[{\"id\":1,\"is_focused\":true,\"tabs\":[{\"id\":1,\"is_focused\":false,\"windows\":[{\"id\":7,\"pid\":100,\"is_focused\":true,\"foreground_processes\":[]}]}]}]\nEOF\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&fake_kitty).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&fake_kitty, perms).unwrap();
    }

    let online_env = HookEnv {
        kitty_bin: fake_kitty,
        ..offline_env
    };

    let post_json = json!({
        "hookEventName": "PostToolUse",
        "conversationId": "conv-primary",
        "cwd": "/tmp/my-repo",
        "toolName": "ask_question"
    })
    .to_string();
    assert_eq!(handle_agy_hook(&post_json, &online_env), "{}");

    let stop_json = json!({
        "hookEventName": "Stop",
        "conversationId": "conv-primary",
        "cwd": "/tmp/my-repo",
        "terminationReason": "NO_TOOL_CALL",
        "fullyIdle": true
    })
    .to_string();
    assert_eq!(handle_agy_hook(&stop_json, &online_env), "{}");

    let events = received.lock().unwrap();
    assert!(events.iter().any(|e| matches!(e, AgentEvent::QuestionAnswered { pid: 500, .. })));
    let completed = events
        .iter()
        .find_map(|e| match e {
            AgentEvent::TurnCompleted {
                pid: 500,
                kitty_focused,
                canceled,
                error,
                ..
            } => Some((*kitty_focused, *canceled, error.clone())),
            _ => None,
        })
        .expect("TurnCompleted event received");
    assert_eq!(completed, (Some(false), false, None));
}

#[test]
fn hook_parses_agy_protojson_tool_call_and_transcript_path() {
    let tmp = tempfile::tempdir().unwrap();
    let agents_dir = tmp.path().join("agents");
    let proc_root = tmp.path().join("proc");
    let sock_path = tmp.path().join("hs.sock");

    write_proc(&proc_root, 700, 1, "agy", 'S', 54321);
    write_proc(&proc_root, 701, 700, "hypersession", 'R', 54325);

    let (received, _server) = spawn_fake_ctl_server(&sock_path);

    let env = HookEnv {
        agents_dir: agents_dir.clone(),
        daemon_socket: sock_path,
        proc_root,
        kitty_socket: Some("unix:/tmp/kitty-2".into()),
        kitty_window_id: Some(12),
        kitty_bin: "/nonexistent/kitty".into(),
        start_pid: 701,
        socket_timeout: Duration::from_millis(200),
        kitty_timeout: Duration::from_millis(50),
        agy_summaries_db_path: None,
    };

    let pre_json = json!({
        "hookEventName": "PreToolUse",
        "conversationId": "conv-proto",
        "cwd": "/tmp/proto-repo",
        "transcriptPath": "/tmp/transcript.jsonl",
        "toolCall": {
            "id": "toolu_01",
            "name": "ask_question",
            "args": {
                "questions": "[{\"is_multi_select\":false,\"options\":[\"(Recommended) Option A\",\"Option B\"],\"question\":\"Which option?\"}]"
            }
        },
        "stepIdx": 19
    })
    .to_string();

    assert_eq!(handle_agy_hook(&pre_json, &env), "{\"decision\":\"allow\"}");
    let desc: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(agents_dir.join("700.json")).unwrap())
            .unwrap();
    assert_eq!(desc["state"], "waiting");
    assert_eq!(desc["session_id"], "conv-proto");

    let post_json = json!({
        "hookEventName": "PostToolUse",
        "conversationId": "conv-proto",
        "cwd": "/tmp/proto-repo",
        "transcriptPath": "/tmp/transcript.jsonl",
        "toolCall": {
            "id": "toolu_01",
            "name": "ask_question",
            "args": {}
        },
        "stepIdx": 19
    })
    .to_string();

    assert_eq!(handle_agy_hook(&post_json, &env), "{}");
    let desc_after: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(agents_dir.join("700.json")).unwrap())
            .unwrap();
    assert_eq!(desc_after["state"], "working");

    let events = received.lock().unwrap();
    assert!(events.iter().any(|e| matches!(
        e,
        AgentEvent::Registered {
            pid: 700,
            transcript_path: Some(p),
            ..
        } if p == Path::new("/tmp/transcript.jsonl")
    )));
    let question = events
        .iter()
        .find_map(|e| match e {
            AgentEvent::NeedsInput {
                pid: 700, question, ..
            } => Some(question),
            _ => None,
        })
        .expect("NeedsInput event received");
    assert_eq!(question.request_id, "toolu_01");
    assert_eq!(question.question, "Which option?");
    assert!(!question.multi_select);
    assert_eq!(question.options.len(), 2);
    assert_eq!(question.options[0].label, "(Recommended) Option A");
    assert_eq!(question.options[1].label, "Option B");
    assert!(
        events
            .iter()
            .any(|e| matches!(e, AgentEvent::QuestionAnswered { pid: 700, .. }))
    );
}

#[test]
fn hook_handles_namespaced_tool_name_and_stringified_object_args() {
    let tmp = tempfile::tempdir().unwrap();
    let agents_dir = tmp.path().join("agents");
    let proc_root = tmp.path().join("proc");
    let sock_path = tmp.path().join("hs.sock");

    write_proc(&proc_root, 800, 1, "agy", 'S', 64321);
    write_proc(&proc_root, 801, 800, "hypersession", 'R', 64325);

    let (received, _server) = spawn_fake_ctl_server(&sock_path);

    let env = HookEnv {
        agents_dir: agents_dir.clone(),
        daemon_socket: sock_path,
        proc_root,
        kitty_socket: Some("unix:/tmp/kitty-3".into()),
        kitty_window_id: Some(15),
        kitty_bin: "/nonexistent/kitty".into(),
        start_pid: 801,
        socket_timeout: Duration::from_millis(200),
        kitty_timeout: Duration::from_millis(50),
        agy_summaries_db_path: None,
    };

    let pre_json = json!({
        "hookEventName": "PreToolUse",
        "conversationId": "conv-ns",
        "cwd": "/tmp/ns-repo",
        "toolCall": {
            "id": "toolu_ns",
            "name": "default_api:ask_question",
            "args": "{\"questions\":[{\"question\":\"Continue?\",\"is_multi_select\":false,\"options\":[\"Yes\",\"No\"]}]}"
        }
    })
    .to_string();

    assert_eq!(handle_agy_hook(&pre_json, &env), "{\"decision\":\"allow\"}");
    let desc: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(agents_dir.join("800.json")).unwrap())
            .unwrap();
    assert_eq!(desc["state"], "waiting");

    let events = received.lock().unwrap();
    let question = events
        .iter()
        .find_map(|e| match e {
            AgentEvent::NeedsInput {
                pid: 800, question, ..
            } => Some(question),
            _ => None,
        })
        .expect("NeedsInput event received");
    assert_eq!(question.request_id, "toolu_ns");
    assert_eq!(question.question, "Continue?");
    assert_eq!(question.options.len(), 2);
}

#[test]
fn parse_ask_question_preserves_all_questions_and_omp_metadata() {
    let multi_payload = json!({
        "questions": [
            {
                "id": "codegraph_scope",
                "header": "Codegraph",
                "question": "Where should initialization run?",
                "multi": false,
                "recommended": 0,
                "options": [
                    { "label": "Every worktree", "description": "All checkouts" },
                    { "label": "Primary only", "description": "Main only" }
                ]
            },
            {
                "id": "extras",
                "header": "Extras",
                "question": "Which extras?",
                "is_multi_select": true,
                "options": ["Metrics", "Tracing", "Alerts"]
            },
            {
                "question": "Commit setup locally?",
                "options": ["Yes", "No"]
            }
        ]
    });

    let pq = parse_ask_question_payload(Some(&multi_payload), Some("req-multi"));
    assert_eq!(pq.request_id, "req-multi");
    assert_eq!(pq.total_questions(), 3);
    assert_eq!(pq.questions.len(), 3);
    assert_eq!(pq.question, "Where should initialization run?");
    assert_eq!(pq.questions[0].header.as_deref(), Some("Codegraph"));
    assert_eq!(pq.questions[0].id.as_deref(), Some("codegraph_scope"));
    assert_eq!(pq.questions[0].recommended, Some(0));
    assert!(!pq.questions[0].multi_select);
    assert!(pq.questions[1].multi_select);
    assert_eq!(pq.questions[1].options.len(), 3);
    assert_eq!(pq.questions[2].question, "Commit setup locally?");
    assert_eq!(pq.questions[2].recommended, None);

    // Stringified JSON variant also preserves all questions.
    let string_payload = json!({
        "questions": serde_json::to_string(&multi_payload["questions"]).unwrap()
    });
    let pq2 = parse_ask_question_payload(Some(&string_payload), Some("req-multi-str"));
    assert_eq!(pq2.questions.len(), 3);
    assert_eq!(pq2.questions[1].question, "Which extras?");
    assert!(pq2.questions[1].multi_select);
}
