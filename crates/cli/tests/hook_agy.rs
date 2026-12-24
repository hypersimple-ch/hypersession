use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde_json::json;

fn bin_path() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_hypersession"))
}

fn invoke_hook(socket: &Path, xdg_state_home: &Path, stdin_json: &str) -> (std::process::Output, Duration) {
    let start = Instant::now();
    let mut child = Command::new(bin_path())
        .arg("--socket")
        .arg(socket)
        .arg("hook")
        .arg("agy")
        .env("XDG_STATE_HOME", xdg_state_home)
        .env("XDG_CONFIG_HOME", xdg_state_home.join("empty-config"))
        .env("HOME", xdg_state_home)
        .env_remove("KITTY_LISTEN_ON")
        .env_remove("KITTY_WINDOW_ID")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn hypersession hook agy");
    child
        .stdin
        .take()
        .unwrap()
        .write_all(stdin_json.as_bytes())
        .unwrap();
    let output = child.wait_with_output().expect("wait hook agy");
    (output, start.elapsed())
}

#[test]
fn hook_agy_binary_offline_returns_allow_and_empty_fast_with_exit_0() {
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("missing.sock");
    let state_home = dir.path().join("state");

    let pre = json!({
        "hookEventName": "PreToolUse",
        "conversationId": "conv-1",
        "cwd": "/tmp/repo",
        "tool_name": "ask_question",
        "tool_input": {
            "questions": "[{\"question\":\"Continue?\",\"options\":[\"Yes\",\"No\"]}]"
        }
    })
    .to_string();
    let (out_pre, elapsed_pre) = invoke_hook(&sock, &state_home, &pre);
    assert!(out_pre.status.success(), "stderr={}", String::from_utf8_lossy(&out_pre.stderr));
    assert_eq!(String::from_utf8_lossy(&out_pre.stdout).trim(), "{\"decision\":\"allow\"}");
    assert!(
        elapsed_pre < Duration::from_millis(250),
        "hook agy took unexpectedly long: {elapsed_pre:?}"
    );

    let stop = json!({
        "hookEventName": "Stop",
        "conversationId": "conv-1",
        "cwd": "/tmp/repo",
        "terminationReason": "NO_TOOL_CALL",
        "fullyIdle": true
    })
    .to_string();
    let (out_stop, _) = invoke_hook(&sock, &state_home, &stop);
    assert!(out_stop.status.success());
    assert_eq!(String::from_utf8_lossy(&out_stop.stdout).trim(), "{}");
}

#[test]
fn hook_agy_binary_delivers_event_to_live_daemon_socket() {
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("hs.sock");
    let db = dir.path().join("hs.db");
    let state_home = dir.path().join("state");

    let mut daemon = Command::new(bin_path())
        .current_dir(dir.path())
        .arg("--headless")
        .arg("--socket")
        .arg(&sock)
        .arg("--db")
        .arg(&db)
        .env("XDG_STATE_HOME", &state_home)
        .env("XDG_CONFIG_HOME", state_home.join("empty-config"))
        .env("HOME", &state_home)
        .env_remove("OPENAI_API_KEY")
        .env_remove("ELEVENLABS_API_KEY")
        .env_remove("GEMINI_API_KEY")
        .env_remove("SUMMARIZER_API_KEY")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn daemon");

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if sock.exists() && std::os::unix::net::UnixStream::connect(&sock).is_ok() {
            break;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(sock.exists(), "daemon socket did not appear");

    let pre = json!({
        "hookEventName": "PreToolUse",
        "conversationId": "conv-live",
        "cwd": "/tmp/repo-live",
        "tool_name": "ask_question",
        "tool_input": {
            "questions": [{
                "question": "Approve rollout?",
                "options": ["Yes", "No"]
            }]
        }
    })
    .to_string();
    let (out, _) = invoke_hook(&sock, &state_home, &pre);
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "{\"decision\":\"allow\"}");

    // Verify daemon processed the WorkerEvent and enqueued an attention item.
    let status_out = Command::new(bin_path())
        .arg("--socket")
        .arg(&sock)
        .arg("ctl")
        .arg("status")
        .env("XDG_CONFIG_HOME", state_home.join("empty-config"))
        .env("HOME", &state_home)
        .output()
        .unwrap();
    assert!(status_out.status.success());
    let status_json: serde_json::Value = serde_json::from_slice(&status_out.stdout).unwrap();
    assert_eq!(status_json["status"]["worker_count"], 1);
    assert_eq!(status_json["status"]["attention_count"], 1);

    let pid = daemon.id().to_string();
    let _ = Command::new("kill").arg("-TERM").arg(&pid).status();
    let _ = daemon.wait();
}
