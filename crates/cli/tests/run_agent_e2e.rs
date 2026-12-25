use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

use hypersession_core::{AgentCli, AgentEvent, CtlRequest};

fn bin_path() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_hypersession"))
}

fn spawn_mock_daemon(sock_path: &Path) -> mpsc::Receiver<CtlRequest> {
    let listener = UnixListener::bind(sock_path).expect("bind mock daemon socket");
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else {
                break;
            };
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            if reader.read_line(&mut line).is_ok() && !line.trim().is_empty() {
                if let Ok(req) = serde_json::from_str::<CtlRequest>(line.trim()) {
                    let _ = tx.send(req);
                }
                let _ = stream.write_all(b"{\"type\":\"ok\"}\n");
                let _ = stream.flush();
            }
        }
    });
    rx
}

fn run_agent_cmd(state_dir: &Path, sock_path: &Path, cli: &str) -> Command {
    let mut cmd = Command::new(bin_path());
    cmd.env("XDG_CONFIG_HOME", "/nonexistent-hypersession-test-config")
        .env("XDG_STATE_HOME", state_dir)
        .env("HYPERSESSION_SOCKET", sock_path)
        .args(["run-agent", "--cli", cli, "--"]);
    cmd
}

#[test]
fn run_agent_clean_exit_online_emits_clean_shutdown_and_removes_descriptor() {
    let dir = tempfile::tempdir().unwrap();
    let state_dir = dir.path().join("state");
    let agents_dir = state_dir.join("hypersession").join("agents");
    let clean_exits_dir = state_dir.join("hypersession").join("clean-exits");
    std::fs::create_dir_all(&agents_dir).unwrap();
    let sock = dir.path().join("daemon.sock");
    let rx = spawn_mock_daemon(&sock);

    let out = run_agent_cmd(&state_dir, &sock, "agy")
        .args([
            "sh",
            "-c",
            &format!("echo '{{}}' > {}/$$.json; exit 0", agents_dir.display()),
        ])
        .output()
        .unwrap();

    assert!(out.status.success(), "expected exit 0, got {:?}", out.status);

    let req = rx
        .recv_timeout(Duration::from_secs(3))
        .expect("expected shutdown event from run-agent");
    match req {
        CtlRequest::AgentEvent {
            event: AgentEvent::Shutdown { cli, pid, clean },
        } => {
            assert_eq!(cli, AgentCli::Agy);
            assert!(pid > 0);
            assert!(clean, "expected clean: true");
            assert!(
                !agents_dir.join(format!("{pid}.json")).exists(),
                "descriptor should be removed on clean exit"
            );
        }
        other => panic!("unexpected request: {other:?}"),
    }

    assert!(
        !clean_exits_dir.exists()
            || std::fs::read_dir(&clean_exits_dir).unwrap().next().is_none(),
        "no clean exit marker should be written when daemon is online"
    );
}

#[test]
fn run_agent_clean_exit_offline_writes_clean_exit_marker_and_removes_descriptor() {
    let dir = tempfile::tempdir().unwrap();
    let state_dir = dir.path().join("state");
    let agents_dir = state_dir.join("hypersession").join("agents");
    let clean_exits_dir = state_dir.join("hypersession").join("clean-exits");
    std::fs::create_dir_all(&agents_dir).unwrap();
    let missing_sock = dir.path().join("missing-daemon.sock");

    let out = run_agent_cmd(&state_dir, &missing_sock, "agy")
        .args([
            "sh",
            "-c",
            &format!("echo '{{}}' > {}/$$.json; exit 0", agents_dir.display()),
        ])
        .output()
        .unwrap();

    assert!(out.status.success(), "expected exit 0, got {:?}", out.status);

    assert!(
        std::fs::read_dir(&agents_dir).unwrap().next().is_none(),
        "descriptor should be removed on offline clean exit"
    );

    let markers: Vec<_> = std::fs::read_dir(&clean_exits_dir)
        .expect("clean-exits dir should exist")
        .flatten()
        .map(|e| e.path())
        .collect();
    assert_eq!(markers.len(), 1, "expected exactly one clean exit marker");
    let marker_json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&markers[0]).unwrap()).unwrap();
    assert_eq!(marker_json["cli"], "agy");
    assert!(marker_json["pid"].as_u64().unwrap_or(0) > 0);
}

#[test]
fn run_agent_nonzero_exit_emits_unclean_shutdown_and_no_marker() {
    let dir = tempfile::tempdir().unwrap();
    let state_dir = dir.path().join("state");
    let clean_exits_dir = state_dir.join("hypersession").join("clean-exits");
    let sock = dir.path().join("daemon.sock");
    let rx = spawn_mock_daemon(&sock);

    let out = run_agent_cmd(&state_dir, &sock, "agy")
        .args(["sh", "-c", "exit 42"])
        .output()
        .unwrap();

    assert_eq!(out.status.code(), Some(42));

    let req = rx
        .recv_timeout(Duration::from_secs(3))
        .expect("expected shutdown event from run-agent");
    match req {
        CtlRequest::AgentEvent {
            event: AgentEvent::Shutdown { cli, clean, .. },
        } => {
            assert_eq!(cli, AgentCli::Agy);
            assert!(!clean, "expected clean: false on non-zero exit");
        }
        other => panic!("unexpected request: {other:?}"),
    }

    assert!(
        !clean_exits_dir.exists()
            || std::fs::read_dir(&clean_exits_dir).unwrap().next().is_none(),
        "no clean exit marker should be written on non-zero exit"
    );
}

fn assert_signal_forwarded_as_unclean(sig_flag: &str) {
    let dir = tempfile::tempdir().unwrap();
    let state_dir = dir.path().join("state");
    let clean_exits_dir = state_dir.join("hypersession").join("clean-exits");
    let sock = dir.path().join("daemon.sock");
    let rx = spawn_mock_daemon(&sock);

    let mut child = run_agent_cmd(&state_dir, &sock, "agy")
        .args([
            "sh",
            "-c",
            "trap 'exit 0' TERM HUP; echo ready; while true; do sleep 0.1; done",
        ])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();

    let stdout = child.stdout.take().unwrap();
    let mut reader = BufReader::new(stdout);
    let mut ready_line = String::new();
    reader.read_line(&mut ready_line).unwrap();
    assert_eq!(ready_line.trim(), "ready");

    let status_kill = Command::new("kill")
        .arg(sig_flag)
        .arg(child.id().to_string())
        .status()
        .unwrap();
    assert!(status_kill.success());

    let status = child.wait().unwrap();
    assert!(
        !status.success(),
        "signal {sig_flag} must not yield a successful exit status: {status:?}"
    );

    let req = rx
        .recv_timeout(Duration::from_secs(3))
        .expect("expected shutdown event after signal");
    match req {
        CtlRequest::AgentEvent {
            event: AgentEvent::Shutdown { cli, clean, .. },
        } => {
            assert_eq!(cli, AgentCli::Agy);
            assert!(!clean, "expected clean: false after {sig_flag}");
        }
        other => panic!("unexpected request: {other:?}"),
    }

    assert!(
        !clean_exits_dir.exists()
            || std::fs::read_dir(&clean_exits_dir).unwrap().next().is_none(),
        "no clean exit marker should be written after {sig_flag}"
    );
}

#[test]
fn run_agent_forwards_sigterm_and_marks_unclean() {
    assert_signal_forwarded_as_unclean("-TERM");
}

#[test]
fn run_agent_forwards_sighup_and_marks_unclean() {
    assert_signal_forwarded_as_unclean("-HUP");
}
