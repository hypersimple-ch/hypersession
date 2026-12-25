use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn bin_path() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_hypersession"))
}

fn isolated_command(bin: &PathBuf) -> Command {
    let mut cmd = Command::new(bin);
    // Do not read the developer's global ~/.config/hypersession/.env in tests.
    cmd.env("XDG_CONFIG_HOME", "/nonexistent-hypersession-test-config");
    cmd
}

fn wait_for_socket(sock: &Path, timeout: Duration) {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if sock.exists() && std::os::unix::net::UnixStream::connect(sock).is_ok() {
            return;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    panic!("timed out waiting for socket {}", sock.display());
}

fn run_ctl(sock: &Path, args: &[&str]) -> serde_json::Value {
    let output = isolated_command(&bin_path())
        .arg("--socket")
        .arg(sock)
        .arg("ctl")
        .args(args)
        .output()
        .expect("failed to invoke hypersession ctl");
    assert!(
        output.status.success(),
        "ctl {:?} failed: stdout={}, stderr={}",
        args,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("ctl stdout should be valid JSON")
}

fn kill_and_wait(mut child: Child, signal: &str) {
    let pid = child.id().to_string();
    let _ = Command::new("kill").arg(signal).arg(&pid).status();
    let status = child.wait().expect("failed to wait for child");
    assert!(status.success() || status.code() == Some(0), "unexpected exit: {status:?}");
}

#[test]
fn headless_daemon_ctl_roundtrip_duplicate_rejection_stale_recovery_and_clean_signals() {
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("hs.sock");
    let db = dir.path().join("hs.db");

    // 1. Seed a stale socket and verify --headless recovers automatically.
    let stale_std = std::os::unix::net::UnixListener::bind(&sock).unwrap();
    drop(stale_std);
    assert!(sock.exists());

    let child = isolated_command(&bin_path())
        .current_dir(dir.path())
        .env("XDG_STATE_HOME", dir.path().join("state"))
        .arg("--headless")
        .arg("--socket")
        .arg(&sock)
        .arg("--db")
        .arg(&db)
        .env("VOICE_PROVIDER", "elevenlabs")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn hypersession --headless");

    wait_for_socket(&sock, Duration::from_secs(5));

    // 2. Concurrent second instance must fail clearly.
    let dup = isolated_command(&bin_path())
        .current_dir(dir.path())
        .env("XDG_STATE_HOME", dir.path().join("state"))
        .arg("--headless")
        .arg("--socket")
        .arg(&sock)
        .arg("--db")
        .arg(&db)
        .output()
        .expect("failed to run second instance");
    assert!(!dup.status.success(), "second instance must exit non-zero");
    let dup_err = String::from_utf8_lossy(&dup.stderr);
    assert!(
        dup_err.contains("already running"),
        "expected clear duplicate-instance error, got: {dup_err}"
    );

    // 3. Round-trip every ctl subcommand action.
    let st = run_ctl(&sock, &["status"]);
    assert_eq!(st["status"]["provider"], "elevenlabs");
    assert_eq!(st["status"]["muted"], false);

    let m = run_ctl(&sock, &["toggle-mute"]);
    assert_eq!(m["status"]["muted"], true);
    let m2 = run_ctl(&sock, &["unmute"]);
    assert_eq!(m2["status"]["muted"], false);
    let m3 = run_ctl(&sock, &["mute"]);
    assert_eq!(m3["status"]["muted"], true);

    let p1 = run_ctl(&sock, &["ptt-down"]);
    assert_eq!(p1["status"]["ptt_active"], true);
    let p2 = run_ctl(&sock, &["ptt-up"]);
    assert_eq!(p2["status"]["ptt_active"], false);
    let p3 = run_ctl(&sock, &["ptt-toggle"]);
    assert_eq!(p3["status"]["ptt_active"], true);

    let v1 = run_ctl(&sock, &["toggle-voice"]);
    assert_eq!(v1["status"]["voice_enabled"], false);
    let v2 = run_ctl(&sock, &["toggle-voice"]);
    assert_eq!(v2["status"]["voice_enabled"], true);

    let sp = run_ctl(&sock, &["switch-provider"]);
    assert_eq!(sp["status"]["provider"], "openai");

    let ft = isolated_command(&bin_path())
        .arg("--socket")
        .arg(&sock)
        .arg("ctl")
        .arg("focus-tui")
        .output()
        .expect("failed to invoke hypersession ctl focus-tui");
    assert!(!ft.status.success(), "focus-tui should fail in headless mode");
    let ft_json: serde_json::Value =
        serde_json::from_slice(&ft.stdout).expect("focus-tui stdout should be valid JSON");
    assert!(
        ft_json["error"]
            .as_str()
            .unwrap_or("")
            .contains("headless"),
        "expected headless error, got: {ft_json}"
    );

    // 4. SIGTERM removes socket cleanly.
    kill_and_wait(child, "-TERM");
    assert!(!sock.exists(), "socket should be removed on SIGTERM");

    // 5. SIGINT removes socket cleanly as well.
    let child2 = isolated_command(&bin_path())
        .current_dir(dir.path())
        .env("XDG_STATE_HOME", dir.path().join("state"))
        .arg("--headless")
        .arg("--socket")
        .arg(&sock)
        .arg("--db")
        .arg(&db)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to spawn hypersession --headless (2)");
    wait_for_socket(&sock, Duration::from_secs(5));
    kill_and_wait(child2, "-INT");
    assert!(!sock.exists(), "socket should be removed on SIGINT");
}
