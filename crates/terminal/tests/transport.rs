use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

use hypersession_core::DispatchMode;
use hypersession_terminal::{
    KittyOmpTransport, OmpIpcRequest, OmpIpcResponse, TerminalTransport, TransportError,
    discover_kitty_sockets_in, format_send_text_payload, parse_kitty_ls_json,
    wrap_command_in_interactive_shell,
};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;

fn write_executable_script(dir: &Path, name: &str, body: &str) -> std::path::PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, body).unwrap();
    let mut perms = std::fs::metadata(&path).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&path, perms).unwrap();
    path
}

#[test]
fn parse_kitty_ls_enforces_three_flag_focus_invariant() {
    let json = r#"[
      {
        "id": 1,
        "is_focused": true,
        "tabs": [
          {
            "id": 10,
            "is_focused": false,
            "windows": [
              {
                "id": 6,
                "pid": 1000,
                "cwd": "/tmp/repo-a",
                "title": "π > repo-a",
                "cmdline": ["/usr/bin/zsh"],
                "foreground_processes": [
                  { "pid": 4132, "cmdline": ["omp"], "cwd": "/tmp/repo-a" }
                ],
                "is_focused": true
              }
            ]
          },
          {
            "id": 11,
            "is_focused": true,
            "windows": [
              {
                "id": 7,
                "pid": 1001,
                "cwd": "/tmp/repo-b",
                "title": "agy > repo-b",
                "cmdline": ["/usr/bin/zsh"],
                "foreground_processes": [
                  { "pid": 4133, "cmdline": ["agy"], "cwd": "/tmp/repo-b" }
                ],
                "is_focused": true
              }
            ]
          }
        ]
      },
      {
        "id": 2,
        "is_focused": false,
        "tabs": [
          {
            "id": 20,
            "is_focused": true,
            "windows": [
              {
                "id": 8,
                "pid": 1002,
                "is_focused": true
              }
            ]
          }
        ]
      }
    ]"#;

    let windows = parse_kitty_ls_json("unix:/tmp/kitty-1", json).unwrap();
    assert_eq!(windows.len(), 3);

    // Tab is unfocused even though OS window and window say focused -> false!
    assert!(!windows[0].is_focused);
    assert!(windows[0].os_window_focused);
    assert!(!windows[0].tab_focused);
    assert!(windows[0].window_focused);
    assert!(windows[0].contains_pid(4132));
    assert!(windows[0].contains_pid(1000));
    assert!(!windows[0].contains_pid(9999));

    // All three flags true -> true!
    assert!(windows[1].is_focused);

    // OS window unfocused -> false!
    assert!(!windows[2].is_focused);
}

#[test]
fn discover_sockets_prefers_env_and_dedups_tmp_entries() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("kitty-200"), "").unwrap();
    std::fs::write(dir.path().join("kitty-100"), "").unwrap();
    std::fs::write(dir.path().join("other-file"), "").unwrap();

    let env_sock = format!("unix:{}/kitty-200", dir.path().display());
    let found = discover_kitty_sockets_in(dir.path(), Some(&env_sock));
    assert_eq!(
        found,
        vec![
            format!("unix:{}/kitty-200", dir.path().display()),
            format!("unix:{}/kitty-100", dir.path().display()),
        ]
    );
}

#[test]
fn bracketed_paste_payload_wraps_with_escape_sequences() {
    assert_eq!(
        format_send_text_payload("hello world", true),
        b"\x1b[200~hello world\x1b[201~"
    );
    assert_eq!(
        format_send_text_payload("plain", false),
        b"plain"
    );
}

#[tokio::test]
async fn kitty_omp_transport_distinguishes_errors_and_handles_stdin_and_timeout() {
    let dir = tempfile::tempdir().unwrap();
    let capture_path = dir.path().join("stdin_capture.bin");
    let args_path = dir.path().join("args.txt");

    let script = format!(
        r#"#!/bin/sh
printf '%s\n' "$@" > "{args}"
case "$*" in
  *"socket-err"*)
    echo "Failed to connect to socket: Connection refused" >&2
    exit 1
    ;;
  *"missing-win"*)
    echo "No matching window found" >&2
    exit 1
    ;;
  *"sleep-test"*)
    sleep 2
    exit 0
    ;;
  *"send-text"*)
    cat > "{capture}"
    exit 0
    ;;
  *"launch"*)
    echo "42"
    exit 0
    ;;
  *"get-text"*)
    printf 'line1\nline2\nline3\n'
    exit 0
    ;;
esac
echo "[]"
"#,
        args = args_path.display(),
        capture = capture_path.display(),
    );
    let fake_kitty = write_executable_script(dir.path(), "fake-kitty", &script);
    let transport = KittyOmpTransport::new()
        .with_kitty_bin(fake_kitty)
        .with_timeouts(Duration::from_millis(200), Duration::from_millis(200))
        .with_ipc_socket_dir(dir.path().to_path_buf());

    // SocketUnavailable
    let err = transport.list_windows("unix:/tmp/socket-err").await.unwrap_err();
    assert!(matches!(err, TransportError::SocketUnavailable(_)), "got {err:?}");

    // WindowClosed
    let err = transport
        .focus_window("unix:/tmp/missing-win", 99)
        .await
        .unwrap_err();
    assert_eq!(
        err,
        TransportError::WindowClosed {
            socket: "unix:/tmp/missing-win".to_string(),
            window_id: 99,
        }
    );

    // close_window passes close-window --match id:<wid>
    transport.close_window("unix:/tmp/ok", 7).await.unwrap();
    let close_args = std::fs::read_to_string(&args_path).unwrap();
    assert!(close_args.contains("close-window"));
    assert!(close_args.contains("--match"));
    assert!(close_args.contains("id:7"));

    // close_window maps missing window to WindowClosed
    let err = transport
        .close_window("unix:/tmp/missing-win", 99)
        .await
        .unwrap_err();
    assert_eq!(
        err,
        TransportError::WindowClosed {
            socket: "unix:/tmp/missing-win".to_string(),
            window_id: 99,
        }
    );

    // Timeout
    let err = transport.list_windows("unix:/tmp/sleep-test").await.unwrap_err();
    assert_eq!(err, TransportError::Timeout);

    // send_text uses stdin + bracketed paste
    transport
        .send_text("unix:/tmp/ok", 7, "fix tests", true)
        .await
        .unwrap();
    let captured = std::fs::read(&capture_path).unwrap();
    assert_eq!(captured, b"\x1b[200~fix tests\x1b[201~");
    let args = std::fs::read_to_string(&args_path).unwrap();
    assert!(args.contains("--stdin"));
    assert!(args.contains("id:7"));

    // get_text respects trailing line count
    let tail = transport.get_text("unix:/tmp/ok", 7, 2).await.unwrap();
    assert_eq!(tail, "line2\nline3");

    // launch_tab returns parsed window id
    let wid = transport
        .launch_tab("unix:/tmp/ok", dir.path(), Some("demo"), &["omp".into()])
        .await
        .unwrap();
    assert_eq!(wid, 42);

    // omp IPC unavailable socket
    let err = transport
        .omp_ipc_request(77777, &OmpIpcRequest::Cancel)
        .await
        .unwrap_err();
    assert_eq!(err, TransportError::OmpIpcUnavailable(77777));

    // omp IPC NDJSON roundtrip
    let ipc_sock = dir.path().join("hypersession-omp-12345.sock");
    let listener = UnixListener::bind(&ipc_sock).unwrap();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (reader, mut writer) = stream.into_split();
        let mut line = String::new();
        BufReader::new(reader).read_line(&mut line).await.unwrap();
        let req: OmpIpcRequest = serde_json::from_str(line.trim()).unwrap();
        assert_eq!(
            req,
            OmpIpcRequest::Dispatch {
                text: "run cargo test".into(),
                mode: Some(DispatchMode::Steer),
            }
        );
        let resp = serde_json::to_string(&OmpIpcResponse {
            ok: true,
            message: Some("dispatched".into()),
            models: None,
            error: None,
        })
        .unwrap();
        writer.write_all(format!("{resp}\n").as_bytes()).await.unwrap();
    });

    let resp = transport
        .omp_ipc_request(
            12345,
            &OmpIpcRequest::Dispatch {
                text: "run cargo test".into(),
                mode: Some(DispatchMode::Steer),
            },
        )
        .await
        .unwrap();
    server.await.unwrap();
    assert!(resp.ok);
    assert_eq!(resp.message.as_deref(), Some("dispatched"));
}

#[tokio::test]
async fn omp_ipc_request_returns_other_not_unavailable_on_post_write_eof() {
    let dir = tempfile::tempdir().unwrap();
    let transport = KittyOmpTransport::new()
        .with_timeouts(Duration::from_millis(200), Duration::from_millis(200))
        .with_ipc_socket_dir(dir.path().to_path_buf());

    let ipc_sock = dir.path().join("hypersession-omp-23456.sock");
    let listener = UnixListener::bind(&ipc_sock).unwrap();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let (reader, _writer) = stream.into_split();
        let mut line = String::new();
        BufReader::new(reader).read_line(&mut line).await.unwrap();
        assert!(line.contains("\"dispatch\""));
        // Drop stream without replying after request was already received.
    });

    let err = transport
        .omp_ipc_request(
            23456,
            &OmpIpcRequest::Dispatch {
                text: "do not resend via kitty".into(),
                mode: Some(DispatchMode::Steer),
            },
        )
        .await
        .unwrap_err();
    server.await.unwrap();
    assert!(
        matches!(err, TransportError::Other(_)),
        "post-write EOF must not masquerade as OmpIpcUnavailable, got {err:?}"
    );
}

#[tokio::test]
async fn omp_bridge_acknowledges_idle_dispatch_before_turn_completes_without_timeout() {
    use std::process::Command;

    let has_tsc = Command::new("tsc")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    let has_node = Command::new("node")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !has_tsc || !has_node {
        eprintln!("skipping JS bridge runtime test (tsc/node unavailable)");
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let bridge_ts = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("assets")
        .join("hypersession-bridge.ts");

    let tsc_out = Command::new("tsc")
        .args([
            "--noCheck",
            "--target",
            "es2022",
            "--module",
            "esnext",
            "--outDir",
            dir.path().to_str().unwrap(),
            bridge_ts.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        tsc_out.status.success(),
        "tsc failed: {}",
        String::from_utf8_lossy(&tsc_out.stderr)
    );
    std::fs::write(dir.path().join("package.json"), r#"{"type":"module"}"#).unwrap();

    let delivered_path = dir.path().join("delivered.json");
    let warnings_path = dir.path().join("warnings.json");
    let ready_path = dir.path().join("ready.txt");
    let harness_path = dir.path().join("harness.mjs");
    std::fs::write(
        &harness_path,
        r#"
import { writeFileSync } from "node:fs";
import { join } from "node:path";

const dir = process.argv[2];
const deliveredPath = process.argv[3];
const warningsPath = process.argv[4];
const readyPath = process.argv[5];

process.env.XDG_RUNTIME_DIR = dir;
process.env.XDG_STATE_HOME = dir;
process.env.HYPERSESSION_SOCKET = join(dir, "no-daemon.sock");

process.on("unhandledRejection", (err) => {
  console.error("UNHANDLED_REJECTION:", err);
  process.exit(99);
});

const { default: register } = await import(join(dir, "hypersession-bridge.js"));

const handlers = new Map();
let idle = true;
const delivered = [];
const warnings = [];
let rejectLateTurn;
let runtimeInitialized = false;

const ctx = {
  cwd: dir,
  isIdle: () => idle,
  abort: () => {
    idle = true;
  },
};

const pi = {
  on(event, fn) {
    const arr = handlers.get(event) ?? [];
    arr.push(fn);
    handlers.set(event, arr);
  },
  getSessionName() {
    if (!runtimeInitialized) {
      throw new Error("Extension runtime not initialized. Action methods cannot be called during extension loading.");
    }
    return undefined;
  },
  sendUserMessage(text, opts) {
    delivered.push({ text, opts: opts ?? null, wasIdle: idle });
    writeFileSync(deliveredPath, JSON.stringify(delivered));
    if (text === "__fail_immediately__") {
      return Promise.reject(new Error("immediate dispatch failure"));
    }
    if (text === "__fail_late__") {
      idle = false;
      return new Promise((_, reject) => {
        rejectLateTurn = () => reject(new Error("late turn failure"));
      });
    }
    if (idle) {
      idle = false;
      // Resolves only after the full turn would finish (longer than client IPC timeout).
      return new Promise(() => {});
    }
    return Promise.resolve();
  },
  logger: {
    warn(msg, meta) {
      warnings.push({ msg, meta });
      writeFileSync(warningsPath, JSON.stringify(warnings));
    },
  },
};

register(pi);
runtimeInitialized = true;
for (const fn of handlers.get("session_start") ?? []) fn({}, ctx);
writeFileSync(readyPath, String(process.pid));

process.on("SIGUSR1", () => {
  rejectLateTurn?.();
});

process.on("SIGTERM", () => {
  for (const fn of handlers.get("session_shutdown") ?? []) fn({}, ctx);
  process.exit(0);
});

setInterval(() => {}, 1000);
"#,
    )
    .unwrap();

    let mut child = tokio::process::Command::new("node")
        .arg(&harness_path)
        .arg(dir.path())
        .arg(&delivered_path)
        .arg(&warnings_path)
        .arg(&ready_path)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();

    let mut child_pid = None;
    for _ in 0..50 {
        if let Ok(raw) = std::fs::read_to_string(&ready_path)
            && let Ok(pid) = raw.trim().parse::<u32>()
            && dir
                .path()
                .join(format!("hypersession-omp-{pid}.sock"))
                .exists()
        {
            child_pid = Some(pid);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let pid = child_pid.expect("bridge harness did not become ready");

    let transport = KittyOmpTransport::new()
        .with_timeouts(Duration::from_millis(300), Duration::from_millis(300))
        .with_ipc_socket_dir(dir.path().to_path_buf());

    // 1. Idle dispatch whose turn stays pending longer than the 300ms IPC timeout
    //    must still succeed promptly so the Orchestrator never times out and retries.
    let res = transport
        .omp_ipc_request(
            pid,
            &OmpIpcRequest::Dispatch {
                text: "check branch".into(),
                mode: Some(DispatchMode::Steer),
            },
        )
        .await;

    // 2. Immediate async rejection must still surface as ok=false.
    let imm_err = transport
        .omp_ipc_request(
            pid,
            &OmpIpcRequest::Dispatch {
                text: "__fail_immediately__".into(),
                mode: Some(DispatchMode::Steer),
            },
        )
        .await;

    // 3. Late rejection after ack must not crash the bridge via unhandledRejection.
    let late_ack = transport
        .omp_ipc_request(
            pid,
            &OmpIpcRequest::Dispatch {
                text: "__fail_late__".into(),
                mode: Some(DispatchMode::Interrupt),
            },
        )
        .await;
    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGUSR1);
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        child.try_wait().unwrap().is_none(),
        "bridge process exited unexpectedly after late turn rejection"
    );

    unsafe {
        libc::kill(pid as libc::pid_t, libc::SIGTERM);
    }
    let output = child.wait_with_output().await.unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);

    let ok_resp = res.unwrap_or_else(|e| panic!("idle dispatch should not time out: {e:?}; stderr={stderr}"));
    assert!(ok_resp.ok, "expected ok=true, got {ok_resp:?}");

    let imm_resp = imm_err.unwrap();
    assert!(!imm_resp.ok, "immediate rejection must return ok=false");
    assert!(
        imm_resp
            .error
            .as_deref()
            .is_some_and(|e| e.contains("immediate dispatch failure")),
        "unexpected immediate error: {imm_resp:?}"
    );

    let late_resp = late_ack.unwrap();
    assert!(late_resp.ok, "late-failing turn should still ack dispatch");

    let delivered: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&delivered_path).unwrap()).unwrap();
    assert_eq!(delivered.as_array().unwrap().len(), 3);
    assert_eq!(delivered[0]["text"], "check branch");
    assert_eq!(delivered[0]["wasIdle"], true);

    let warnings: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&warnings_path).unwrap()).unwrap();
    assert!(
        warnings
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w["meta"]["error"] == "late turn failure"),
        "expected late failure to be logged, got {warnings:?}"
    );
}

#[test]
fn omp_bridge_classifies_clean_and_fatal_exits_and_writes_offline_marker() {
    use std::process::Command;
    let has_tsc = Command::new("tsc")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    let has_node = Command::new("node")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !has_tsc || !has_node {
        eprintln!("skipping JS bridge shutdown test (tsc/node unavailable)");
        return;
    }

    let dir = tempfile::tempdir().unwrap();
    let bridge_ts = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("assets")
        .join("hypersession-bridge.ts");

    let tsc_out = Command::new("tsc")
        .args([
            "--noCheck",
            "--target",
            "es2022",
            "--module",
            "esnext",
            "--outDir",
            dir.path().to_str().unwrap(),
            bridge_ts.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        tsc_out.status.success(),
        "tsc failed: {}",
        String::from_utf8_lossy(&tsc_out.stderr)
    );
    std::fs::write(dir.path().join("package.json"), r#"{"type":"module"}"#).unwrap();

    let scenario_script = dir.path().join("shutdown_harness.mjs");
    std::fs::write(
        &scenario_script,
        r#"
import { createServer } from "node:net";
import { readdirSync, readFileSync } from "node:fs";
import { join } from "node:path";

const dir = process.argv[2];
const mode = process.argv[3];
const stateDir = join(dir, `state-${mode}`);
const sockPath = mode === "offline"
  ? join(dir, `missing-${mode}.sock`)
  : join(dir, `daemon-${mode}.sock`);

process.env.XDG_RUNTIME_DIR = stateDir;
process.env.XDG_STATE_HOME = stateDir;
process.env.HYPERSESSION_SOCKET = sockPath;

const events = [];
let server = null;
if (mode !== "offline") {
  server = createServer((socket) => {
    let buf = "";
    socket.on("data", (chunk) => {
      buf += chunk.toString("utf8");
      let nl = buf.indexOf("\n");
      while (nl !== -1) {
        const line = buf.slice(0, nl).trim();
        buf = buf.slice(nl + 1);
        nl = buf.indexOf("\n");
        if (line) events.push(JSON.parse(line));
      }
    });
  });
  await new Promise((resolve) => server.listen(sockPath, resolve));
}

const { default: register } = await import(join(dir, "hypersession-bridge.js"));
const handlers = new Map();
const pi = {
  on(event, fn) {
    const arr = handlers.get(event) ?? [];
    arr.push(fn);
    handlers.set(event, arr);
  },
};
register(pi);

if (mode === "clean-online" || mode === "offline") {
  for (const fn of handlers.get("session_shutdown") ?? []) {
    fn({}, {});
  }
} else if (mode === "sigterm") {
  process.on("SIGTERM", () => {});
  process.emit("SIGTERM", "SIGTERM");
} else if (mode === "sighup") {
  process.on("SIGHUP", () => {});
  process.emit("SIGHUP", "SIGHUP");
} else if (mode === "uncaught") {
  process.on("uncaughtException", () => {});
  process.emit("uncaughtException", new Error("boom"));
}

await new Promise((resolve) => setTimeout(resolve, 100));
if (server) server.close();

const markersDir = join(stateDir, "hypersession", "clean-exits");
let markers = [];
try {
  markers = readdirSync(markersDir).map((f) => JSON.parse(readFileSync(join(markersDir, f), "utf8")));
} catch {
  // missing dir means zero markers
}

console.log(JSON.stringify({ events, markers }));
process.exit(0);
"#,
    )
    .unwrap();

    for (mode, expect_clean, expect_marker) in [
        ("clean-online", Some(true), false),
        ("offline", None, true),
        ("sigterm", Some(false), false),
        ("sighup", Some(false), false),
        ("uncaught", Some(false), false),
    ] {
        let out = Command::new("node")
            .arg(&scenario_script)
            .arg(dir.path())
            .arg(mode)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "mode {mode} failed: stderr={}",
            String::from_utf8_lossy(&out.stderr)
        );
        let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        if let Some(expected) = expect_clean {
            let shutdown_event = parsed["events"]
                .as_array()
                .unwrap()
                .iter()
                .find(|e| e["event"]["type"] == "shutdown")
                .unwrap_or_else(|| panic!("mode {mode} missing shutdown event: {parsed}"));
            assert_eq!(
                shutdown_event["event"]["clean"].as_bool(),
                Some(expected),
                "mode {mode} unexpected clean flag: {shutdown_event}"
            );
        }
        let marker_count = parsed["markers"].as_array().unwrap().len();
        if expect_marker {
            assert_eq!(marker_count, 1, "mode {mode} expected 1 marker: {parsed}");
            assert_eq!(parsed["markers"][0]["cli"], "omp");
        } else {
            assert_eq!(marker_count, 0, "mode {mode} expected 0 markers: {parsed}");
        }
    }
}

#[test]
fn wrap_command_in_interactive_shell_supports_zsh_bash_fish_and_fallbacks() {
    let cmd = vec![
        "/home/user/.local/bin/hypersession".to_string(),
        "run-agent".to_string(),
        "--cli".to_string(),
        "agy".to_string(),
        "--".to_string(),
        "agy".to_string(),
    ];

    for shell in ["/usr/bin/zsh", "/bin/bash"] {
        assert_eq!(
            wrap_command_in_interactive_shell(&cmd, Some(shell)),
            vec![
                shell.to_string(),
                "-ic".to_string(),
                "exec -- \"$@\"".to_string(),
                "_".to_string(),
                cmd[0].clone(),
                cmd[1].clone(),
                cmd[2].clone(),
                cmd[3].clone(),
                cmd[4].clone(),
                cmd[5].clone(),
            ]
        );
    }

    assert_eq!(
        wrap_command_in_interactive_shell(&cmd, Some("/usr/bin/fish")),
        vec![
            "/usr/bin/fish".to_string(),
            "-ic".to_string(),
            "exec $argv".to_string(),
            "--".to_string(),
            cmd[0].clone(),
            cmd[1].clone(),
            cmd[2].clone(),
            cmd[3].clone(),
            cmd[4].clone(),
            cmd[5].clone(),
        ]
    );

    assert_eq!(wrap_command_in_interactive_shell(&cmd, None), cmd);
    assert_eq!(wrap_command_in_interactive_shell(&cmd, Some("")), cmd);
    assert_eq!(wrap_command_in_interactive_shell(&cmd, Some("/bin/sh")), cmd);
    assert!(wrap_command_in_interactive_shell(&[], Some("/usr/bin/zsh")).is_empty());
}

#[tokio::test]
async fn launch_tab_wraps_supported_shell_and_falls_back_to_env_path() {
    let dir = tempfile::tempdir().unwrap();
    let args_path = dir.path().join("launch_args.txt");
    let script = format!(
        r#"#!/bin/sh
printf '%s\n' "$@" > "{args}"
echo "99"
"#,
        args = args_path.display(),
    );
    let fake_kitty = write_executable_script(dir.path(), "fake-kitty-launch", &script);

    let cmd = vec![
        "hypersession".to_string(),
        "run-agent".to_string(),
        "--cli".to_string(),
        "agy".to_string(),
        "--".to_string(),
        "agy".to_string(),
    ];

    // Supported shell: wraps via interactive shell and does not pass --env.
    let zsh_transport = KittyOmpTransport::new()
        .with_kitty_bin(fake_kitty.clone())
        .with_shell(Some("/usr/bin/zsh".to_string()));
    let wid = zsh_transport
        .launch_tab("unix:/tmp/ok", dir.path(), Some("demo"), &cmd)
        .await
        .unwrap();
    assert_eq!(wid, 99);
    let zsh_args: Vec<String> = std::fs::read_to_string(&args_path)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert!(
        !zsh_args.iter().any(|a| a == "--env"),
        "did not expect --env when shell wraps command: {zsh_args:?}"
    );
    let sep = zsh_args.iter().position(|a| a == "--").unwrap();
    assert_eq!(
        &zsh_args[sep + 1..],
        &[
            "/usr/bin/zsh",
            "-ic",
            "exec -- \"$@\"",
            "_",
            "hypersession",
            "run-agent",
            "--cli",
            "agy",
            "--",
            "agy",
        ]
    );

    // Unsupported shell (or None): forwards --env PATH=... when set, then -- and raw cmd.
    let sh_transport = KittyOmpTransport::new()
        .with_kitty_bin(fake_kitty)
        .with_shell(Some("/bin/sh".to_string()));
    let wid = sh_transport
        .launch_tab("unix:/tmp/ok", dir.path(), Some("demo"), &cmd)
        .await
        .unwrap();
    assert_eq!(wid, 99);
    let sh_args: Vec<String> = std::fs::read_to_string(&args_path)
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    if let Ok(path) = std::env::var("PATH")
        && !path.is_empty()
    {
        let env_idx = sh_args.iter().position(|a| a == "--env").unwrap();
        assert_eq!(sh_args[env_idx + 1], format!("PATH={path}"));
    }
    let sep = sh_args.iter().position(|a| a == "--").unwrap();
    assert_eq!(&sh_args[sep + 1..], cmd.as_slice());
}
