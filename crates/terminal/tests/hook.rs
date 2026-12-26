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
                    stopped_agents: None,
                    restored_agents: None,
                    failed_restores: None,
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

#[test]
fn hook_session_start_records_descriptor_and_emits_registered() {
    let tmp = tempfile::tempdir().unwrap();
    let agents_dir = tmp.path().join("agents");
    let proc_root = tmp.path().join("proc");
    let sock_path = tmp.path().join("hs.sock");

    write_proc(&proc_root, 900, 1, "agy", 'S', 74321);
    write_proc(&proc_root, 901, 900, "hypersession", 'R', 74325);

    let (received, _server) = spawn_fake_ctl_server(&sock_path);

    let env = HookEnv {
        agents_dir: agents_dir.clone(),
        daemon_socket: sock_path,
        proc_root,
        kitty_socket: Some("unix:/tmp/kitty-4".into()),
        kitty_window_id: Some(21),
        kitty_bin: "/nonexistent/kitty".into(),
        start_pid: 901,
        socket_timeout: Duration::from_millis(200),
        kitty_timeout: Duration::from_millis(50),
        agy_summaries_db_path: None,
    };

    let session_start_json = json!({
        "hookEventName": "SessionStart",
        "conversationId": "conv-early",
        "cwd": "/tmp/early-repo",
        "transcriptPath": "/tmp/early-transcript.jsonl"
    })
    .to_string();

    assert_eq!(handle_agy_hook(&session_start_json, &env), "{}");

    let desc: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(agents_dir.join("900.json")).unwrap())
            .unwrap();
    assert_eq!(desc["pid"], 900);
    assert_eq!(desc["session_id"], "conv-early");
    assert_eq!(desc["cwd"], "/tmp/early-repo");
    assert_eq!(desc["transcript_path"], "/tmp/early-transcript.jsonl");
    assert_eq!(desc["state"], "idle");

    let events = received.lock().unwrap();
    assert_eq!(events.len(), 1);
    match &events[0] {
        AgentEvent::Registered {
            cli,
            pid,
            cwd,
            session_id,
            transcript_path,
            ..
        } => {
            assert_eq!(*cli, hypersession_core::AgentCli::Agy);
            assert_eq!(*pid, 900);
            assert_eq!(cwd, Path::new("/tmp/early-repo"));
            assert_eq!(session_id.as_deref(), Some("conv-early"));
            assert_eq!(
                transcript_path.as_deref(),
                Some(Path::new("/tmp/early-transcript.jsonl"))
            );
        }
        other => panic!("expected Registered event, got {other:?}"),
    }
}

#[test]
fn hook_pre_invocation_zero_marks_working_emits_registered_and_turn_started_and_filters_foreign() {
    let tmp = tempfile::tempdir().unwrap();
    let agents_dir = tmp.path().join("agents");
    let proc_root = tmp.path().join("proc");
    let sock_path = tmp.path().join("hs.sock");

    write_proc(&proc_root, 1000, 1, "agy", 'S', 84321);
    write_proc(&proc_root, 1001, 1000, "hypersession", 'R', 84325);

    let (received, _server) = spawn_fake_ctl_server(&sock_path);

    let env = HookEnv {
        agents_dir: agents_dir.clone(),
        daemon_socket: sock_path,
        proc_root,
        kitty_socket: Some("unix:/tmp/kitty-5".into()),
        kitty_window_id: Some(33),
        kitty_bin: "/nonexistent/kitty".into(),
        start_pid: 1001,
        socket_timeout: Duration::from_millis(200),
        kitty_timeout: Duration::from_millis(50),
        agy_summaries_db_path: None,
    };

    // First invocation of a brand new conversation emits Registered then TurnStarted.
    let pre_inv_0 = json!({
        "hookEventName": "PreInvocation",
        "invocationNum": 0,
        "conversationId": "conv-root",
        "cwd": "/tmp/inv-repo",
        "transcriptPath": "/tmp/inv-transcript.jsonl"
    })
    .to_string();

    assert_eq!(handle_agy_hook(&pre_inv_0, &env), "{}");

    let desc: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(agents_dir.join("1000.json")).unwrap())
            .unwrap();
    assert_eq!(desc["pid"], 1000);
    assert_eq!(desc["session_id"], "conv-root");
    assert_eq!(desc["cwd"], "/tmp/inv-repo");
    assert_eq!(desc["transcript_path"], "/tmp/inv-transcript.jsonl");
    assert_eq!(desc["state"], "working");

    // Subsequent invocation (invocationNum == 1) does not emit Registered or TurnStarted.
    let pre_inv_1 = json!({
        "hookEventName": "PreInvocation",
        "invocationNum": 1,
        "conversationId": "conv-root",
        "cwd": "/tmp/inv-repo"
    })
    .to_string();
    assert_eq!(handle_agy_hook(&pre_inv_1, &env), "{}");

    // Foreign subagent PreInvocation must be ignored without overwriting descriptor or emitting.
    let foreign_pre_inv = json!({
        "hookEventName": "PreInvocation",
        "invocationNum": 0,
        "conversationId": "conv-subagent",
        "cwd": "/tmp/other-repo"
    })
    .to_string();
    assert_eq!(handle_agy_hook(&foreign_pre_inv, &env), "{}");

    let desc_after: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(agents_dir.join("1000.json")).unwrap())
            .unwrap();
    assert_eq!(desc_after["session_id"], "conv-root");
    assert_eq!(desc_after["cwd"], "/tmp/inv-repo");
    assert_eq!(desc_after["state"], "working");

    let events = received.lock().unwrap();
    assert_eq!(events.len(), 2, "expected Registered + TurnStarted only, got {events:?}");
    assert!(matches!(
        &events[0],
        AgentEvent::Registered {
            cli: hypersession_core::AgentCli::Agy,
            pid: 1000,
            session_id: Some(sid),
            transcript_path: Some(tp),
            ..
        } if sid == "conv-root" && tp == Path::new("/tmp/inv-transcript.jsonl")
    ));
    assert!(matches!(
        &events[1],
        AgentEvent::TurnStarted {
            cli: hypersession_core::AgentCli::Agy,
            pid: 1000,
            source: None,
        }
    ));
}

#[test]
fn hook_stop_not_fully_idle_and_pre_invocation_from_idle_emit_turn_started() {
    let tmp = tempfile::tempdir().unwrap();
    let agents_dir = tmp.path().join("agents");
    let proc_root = tmp.path().join("proc");
    let sock_path = tmp.path().join("hs.sock");

    write_proc(&proc_root, 1100, 1, "agy", 'S', 94321);
    write_proc(&proc_root, 1101, 1100, "hypersession", 'R', 94325);

    let (received, _server) = spawn_fake_ctl_server(&sock_path);

    let env = HookEnv {
        agents_dir: agents_dir.clone(),
        daemon_socket: sock_path,
        proc_root,
        kitty_socket: Some("unix:/tmp/kitty-6".into()),
        kitty_window_id: Some(44),
        kitty_bin: "/nonexistent/kitty".into(),
        start_pid: 1101,
        socket_timeout: Duration::from_millis(200),
        kitty_timeout: Duration::from_millis(50),
        agy_summaries_db_path: None,
    };

    // Seed descriptor in "idle" state.
    let seed = json!({
        "hookEventName": "SessionStart",
        "conversationId": "conv-bg",
        "cwd": "/tmp/bg-repo"
    })
    .to_string();
    assert_eq!(handle_agy_hook(&seed, &env), "{}");

    // Stop with fullyIdle: false keeps state "working" and emits TurnStarted.
    let stop_bg = json!({
        "hookEventName": "Stop",
        "conversationId": "conv-bg",
        "cwd": "/tmp/bg-repo",
        "fullyIdle": false,
        "terminationReason": "NO_TOOL_CALL"
    })
    .to_string();
    assert_eq!(handle_agy_hook(&stop_bg, &env), "{}");

    let desc_after_stop: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(agents_dir.join("1100.json")).unwrap())
            .unwrap();
    assert_eq!(desc_after_stop["state"], "working");

    // PreInvocation with invocationNum: 1 while already "working" does NOT emit TurnStarted.
    let pre_inv_working = json!({
        "hookEventName": "PreInvocation",
        "invocationNum": 1,
        "conversationId": "conv-bg",
        "cwd": "/tmp/bg-repo"
    })
    .to_string();
    assert_eq!(handle_agy_hook(&pre_inv_working, &env), "{}");

    // Transition back to "idle" via a normal Stop, then verify PreInvocation(invocationNum: 1)
    // while "idle" transitions to "working" and emits TurnStarted.
    let stop_idle = json!({
        "hookEventName": "Stop",
        "conversationId": "conv-bg",
        "cwd": "/tmp/bg-repo",
        "fullyIdle": true,
        "terminationReason": "NO_TOOL_CALL"
    })
    .to_string();
    assert_eq!(handle_agy_hook(&stop_idle, &env), "{}");

    let pre_inv_from_idle = json!({
        "hookEventName": "PreInvocation",
        "invocationNum": 1,
        "conversationId": "conv-bg",
        "cwd": "/tmp/bg-repo"
    })
    .to_string();
    assert_eq!(handle_agy_hook(&pre_inv_from_idle, &env), "{}");

    let desc_after_inv: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(agents_dir.join("1100.json")).unwrap())
            .unwrap();
    assert_eq!(desc_after_inv["state"], "working");

    let events = received.lock().unwrap();
    let turn_started_count = events
        .iter()
        .filter(|e| matches!(e, AgentEvent::TurnStarted { pid: 1100, .. }))
        .count();
    assert_eq!(
        turn_started_count, 2,
        "expected TurnStarted from Stop(fullyIdle=false) and PreInvocation(1) from idle, got {events:?}"
    );
}

#[test]
fn post_tool_use_extracts_manual_answer_text_from_tool_response() {
    let dir = tempfile::tempdir().unwrap();
    let agents_dir = dir.path().join("agents");
    let proc_root = dir.path().join("proc");
    let sock_path = dir.path().join("ctl.sock");
    write_proc(&proc_root, 1200, 1, "agy", 'S', 99);

    let (received, _server) = spawn_fake_ctl_server(&sock_path);
    let env = HookEnv {
        agents_dir,
        daemon_socket: sock_path,
        proc_root,
        kitty_socket: None,
        kitty_window_id: None,
        kitty_bin: "kitty".into(),
        start_pid: 1200,
        socket_timeout: Duration::from_millis(500),
        kitty_timeout: Duration::from_millis(100),
        agy_summaries_db_path: None,
    };

    let post_payload = json!({
        "hookEventName": "PostToolUse",
        "conversationId": "conv-ans",
        "cwd": "/tmp/repo",
        "toolName": "ask_question",
        "toolResponse": "Created At: 2026-12-25T10:00:00Z\nA1: Postgres\nA2: Yes"
    })
    .to_string();
    assert_eq!(handle_agy_hook(&post_payload, &env), "{}");

    let events = received.lock().unwrap();
    let qa = events.iter().find_map(|e| match e {
        AgentEvent::QuestionAnswered {
            pid: 1200, answer, ..
        } => Some(answer.clone()),
        _ => None,
    });
    assert_eq!(qa, Some(Some("A1: Postgres A2: Yes".to_string())));
}
