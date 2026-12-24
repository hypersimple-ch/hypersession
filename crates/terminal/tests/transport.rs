use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::time::Duration;

use hypersession_core::DispatchMode;
use hypersession_terminal::{
    KittyOmpTransport, OmpIpcRequest, OmpIpcResponse, TerminalTransport, TransportError,
    discover_kitty_sockets_in, format_send_text_payload, parse_kitty_ls_json,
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
