use std::path::PathBuf;

use hypersession_core::{AgentCli, AgentStatus};
use hypersession_terminal::{
    DescriptorSource, DiscoveryPaths, KittyForegroundProcess, KittyWindowInfo, discover_agents,
    is_pid_alive_with_start_time, parse_proc_stat,
};

fn fake_stat(pid: u32, comm: &str, state: char, ppid: u32, start_time: u64) -> String {
    // 19 fields (indices 0..=18) after state/ppid? No: index 0=state, 1=ppid, ..., 19=start_time.
    let mut fields: Vec<String> = vec![state.to_string(), ppid.to_string()];
    for _ in 2..19 {
        fields.push("0".to_string());
    }
    fields.push(start_time.to_string());
    fields.push("0".to_string());
    format!("{pid} ({comm}) {}", fields.join(" "))
}

fn write_proc_entry(proc_root: &std::path::Path, pid: u32, comm: &str, state: char, start_time: u64) {
    let dir = proc_root.join(pid.to_string());
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("stat"), fake_stat(pid, comm, state, 1, start_time)).unwrap();
}

#[test]
fn parse_proc_stat_handles_spaces_and_parens_in_comm() {
    let line = fake_stat(4242, "my (agent) cli", 'S', 100, 8158036);
    let parsed = parse_proc_stat(&line).unwrap();
    assert_eq!(parsed.pid, 4242);
    assert_eq!(parsed.comm, "my (agent) cli");
    assert_eq!(parsed.state, 'S');
    assert_eq!(parsed.ppid, 100);
    assert_eq!(parsed.start_time, 8158036);
    assert!(parsed.is_alive());

    let zombie = parse_proc_stat(&fake_stat(4243, "omp", 'Z', 1, 99)).unwrap();
    assert!(!zombie.is_alive());
}

#[test]
fn discovery_guards_pid_reuse_prefers_hypersession_and_keeps_session_bridge_read_only() {
    let dir = tempfile::tempdir().unwrap();
    let hs_dir = dir.path().join("hypersession-agents");
    let sb_dir = dir.path().join("session-bridge");
    let proc_root = dir.path().join("proc");
    std::fs::create_dir_all(&hs_dir).unwrap();
    std::fs::create_dir_all(&sb_dir).unwrap();
    std::fs::create_dir_all(&proc_root).unwrap();

    // PID 1001: live omp in Hypersession descriptor AND stale duplicate in session-bridge
    write_proc_entry(&proc_root, 1001, "omp", 'S', 5000);
    std::fs::write(
        hs_dir.join("1001.json"),
        r#"{
            "cli": "omp",
            "pid": 1001,
            "proc_start_time": 5000,
            "session_id": "hs-sess-1",
            "title": "auth-agent",
            "cwd": "/tmp/auth",
            "kitty_socket": "unix:/tmp/kitty-1",
            "kitty_window_id": 10,
            "state": "working",
            "ipc_socket": "/tmp/hypersession-omp-1001.sock"
        }"#,
    )
    .unwrap();
    let sb_dup_content = r#"{
        "pid": 1001,
        "sessionName": "old-name",
        "kittyWindowId": 10,
        "kittySocketPath": "unix:/tmp/kitty-1",
        "state": "idle",
        "cwd": "/tmp/auth",
        "startTime": 5000
    }"#;
    std::fs::write(sb_dir.join("1001.json"), sb_dup_content).unwrap();

    // PID 1002: live agy adopted from session-bridge read-only fallback
    write_proc_entry(&proc_root, 1002, "agy", 'S', 6000);
    let sb_agy_content = r#"{
        "pid": 1002,
        "sessionName": "✦ Billing",
        "kittyWindowId": 11,
        "kittySocketPath": "unix:/tmp/kitty-1",
        "state": "waiting",
        "cwd": "/tmp/billing",
        "agyConversationId": "conv-abc-123",
        "conversationTitle": "Fix invoice rounding",
        "startTime": 6000
    }"#;
    std::fs::write(sb_dir.join("1002.json"), sb_agy_content).unwrap();

    // PID 1003: PID REUSED! descriptor says startTime 7000, /proc says 9999
    write_proc_entry(&proc_root, 1003, "bash", 'S', 9999);
    let sb_reused_content = r#"{
        "pid": 1003,
        "sessionName": "stale-reused",
        "state": "working",
        "cwd": "/tmp/stale",
        "startTime": 7000
    }"#;
    std::fs::write(sb_dir.join("1003.json"), sb_reused_content).unwrap();

    // PID 1004: zombie process
    write_proc_entry(&proc_root, 1004, "omp", 'Z', 8000);
    std::fs::write(
        hs_dir.join("1004.json"),
        r#"{"cli":"omp","pid":1004,"proc_start_time":8000,"cwd":"/tmp/dead","state":"idle"}"#,
    )
    .unwrap();

    // Lockfile and tmp file should be ignored
    std::fs::write(sb_dir.join(".1002.lock"), "").unwrap();
    std::fs::write(sb_dir.join("1002.json.tmp"), "{").unwrap();

    assert!(!is_pid_alive_with_start_time(&proc_root, 1003, Some(7000)));
    assert!(is_pid_alive_with_start_time(&proc_root, 1003, Some(9999)));

    let kitty_windows = vec![
        KittyWindowInfo {
            socket: "unix:/tmp/kitty-1".into(),
            os_window_id: 1,
            tab_id: 1,
            window_id: 10,
            pid: 900,
            cwd: Some("/tmp/auth".into()),
            title: Some("auth".into()),
            cmdline: vec!["zsh".into()],
            foreground_processes: vec![KittyForegroundProcess {
                pid: 1001,
                cmdline: vec!["omp".into()],
                cwd: Some("/tmp/auth".into()),
            }],
            is_focused: true,
            os_window_focused: true,
            tab_focused: true,
            window_focused: true,
        },
    ];

    let paths = DiscoveryPaths {
        hypersession_agents_dir: hs_dir,
        session_bridge_dir: sb_dir.clone(),
        proc_root,
        agy_summaries_db_path: None,
    };

    let discovered = discover_agents(&paths, &kitty_windows);
    assert_eq!(discovered.len(), 2);

    let omp = discovered.iter().find(|w| w.pid == 1001).unwrap();
    assert_eq!(omp.source, DescriptorSource::Hypersession);
    assert_eq!(omp.cli, AgentCli::Omp);
    assert_eq!(omp.name, "auth-agent");
    assert_eq!(omp.session_name.as_deref(), Some("auth-agent"));
    assert_eq!(omp.status, AgentStatus::Running);
    assert_eq!(omp.kitty_focused, Some(true));
    assert_eq!(omp.ipc_socket, Some(PathBuf::from("/tmp/hypersession-omp-1001.sock")));

    let agy = discovered.iter().find(|w| w.pid == 1002).unwrap();
    assert_eq!(agy.source, DescriptorSource::SessionBridge);
    assert_eq!(agy.cli, AgentCli::Agy);
    assert_eq!(agy.name, "Fix invoice rounding");
    assert_eq!(agy.session_id.as_deref(), Some("conv-abc-123"));
    assert_eq!(agy.session_name.as_deref(), Some("Fix invoice rounding"));
    assert_eq!(agy.status, AgentStatus::NeedsInput);

    // Confirm session-bridge files are completely untouched (strictly read-only).
    assert_eq!(std::fs::read_to_string(sb_dir.join("1001.json")).unwrap(), sb_dup_content);
    assert_eq!(std::fs::read_to_string(sb_dir.join("1002.json")).unwrap(), sb_agy_content);
    assert_eq!(std::fs::read_to_string(sb_dir.join("1003.json")).unwrap(), sb_reused_content);
    assert!(sb_dir.join(".1002.lock").exists());
    assert!(sb_dir.join("1002.json.tmp").exists());
}

#[test]
fn discovery_populates_agy_session_name_from_summaries_db() {
    let dir = tempfile::tempdir().unwrap();
    let hs_dir = dir.path().join("hypersession-agents");
    let sb_dir = dir.path().join("session-bridge");
    let proc_root = dir.path().join("proc");
    let db_path = dir.path().join("conversation_summaries.db");
    std::fs::create_dir_all(&hs_dir).unwrap();
    std::fs::create_dir_all(&sb_dir).unwrap();
    std::fs::create_dir_all(&proc_root).unwrap();

    let conn = rusqlite::Connection::open(&db_path).unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE conversation_summaries (
            conversation_id TEXT PRIMARY KEY,
            title TEXT
        );
        INSERT INTO conversation_summaries (conversation_id, title)
            VALUES ('conv-live-1', 'TUI Agent Row Polish');
        "#,
    )
    .unwrap();
    drop(conn);

    write_proc_entry(&proc_root, 2001, "agy", 'S', 4242);
    std::fs::write(
        hs_dir.join("2001.json"),
        r#"{
            "cli": "agy",
            "pid": 2001,
            "proc_start_time": 4242,
            "session_id": "conv-live-1",
            "cwd": "/tmp/my-app",
            "state": "working"
        }"#,
    )
    .unwrap();

    let paths = DiscoveryPaths {
        hypersession_agents_dir: hs_dir,
        session_bridge_dir: sb_dir,
        proc_root,
        agy_summaries_db_path: Some(db_path),
    };

    let discovered = discover_agents(&paths, &[]);
    assert_eq!(discovered.len(), 1);
    assert_eq!(discovered[0].name, "my-app");
    assert_eq!(
        discovered[0].session_name.as_deref(),
        Some("TUI Agent Row Polish")
    );
}

#[test]
fn discovery_merges_newer_session_bridge_status_without_downgrading_working_to_idle() {
    let dir = tempfile::tempdir().unwrap();
    let hs_dir = dir.path().join("hypersession-agents");
    let sb_dir = dir.path().join("session-bridge");
    let proc_root = dir.path().join("proc");
    std::fs::create_dir_all(&hs_dir).unwrap();
    std::fs::create_dir_all(&sb_dir).unwrap();
    std::fs::create_dir_all(&proc_root).unwrap();

    // PID 3001: stale hypersession "idle" overridden by newer session-bridge "working"
    write_proc_entry(&proc_root, 3001, "agy", 'S', 1111);
    std::fs::write(
        hs_dir.join("3001.json"),
        r#"{
            "cli": "agy",
            "pid": 3001,
            "proc_start_time": 1111,
            "cwd": "/tmp/app-a",
            "state": "idle",
            "updated_at": "2026-12-25T21:50:00Z"
        }"#,
    )
    .unwrap();
    let sb_3001 = r#"{
        "pid": 3001,
        "sessionName": "✦ Working Session",
        "conversationTitle": "Working Session",
        "agyConversationId": "conv-3001",
        "state": "working",
        "cwd": "/tmp/app-a",
        "startTime": 1111,
        "updatedAt": "2026-12-25T21:58:00Z"
    }"#;
    std::fs::write(sb_dir.join("3001.json"), sb_3001).unwrap();

    // PID 3002: hypersession "working" must NOT be downgraded by newer session-bridge "idle"
    write_proc_entry(&proc_root, 3002, "agy", 'S', 2222);
    std::fs::write(
        hs_dir.join("3002.json"),
        r#"{
            "cli": "agy",
            "pid": 3002,
            "proc_start_time": 2222,
            "cwd": "/tmp/app-b",
            "state": "working",
            "updated_at": "2026-12-25T21:50:00Z"
        }"#,
    )
    .unwrap();
    let sb_3002 = r#"{
        "pid": 3002,
        "state": "idle",
        "cwd": "/tmp/app-b",
        "startTime": 2222,
        "updatedAt": "2026-12-25T21:59:00Z"
    }"#;
    std::fs::write(sb_dir.join("3002.json"), sb_3002).unwrap();

    // PID 3003: session-bridge-only "waiting" with agyWaitReason="completion" -> Completed
    write_proc_entry(&proc_root, 3003, "agy", 'S', 3333);
    let sb_3003 = r#"{
        "pid": 3003,
        "sessionName": "✦ Done Session",
        "agyConversationId": "conv-3003",
        "state": "waiting",
        "agyWaitReason": "completion",
        "cwd": "/tmp/app-c",
        "startTime": 3333,
        "updatedAt": "2026-12-25T21:59:00Z"
    }"#;
    std::fs::write(sb_dir.join("3003.json"), sb_3003).unwrap();

    // PID 3004: session-bridge-only "waiting" with agyWaitReason="input" -> NeedsInput
    write_proc_entry(&proc_root, 3004, "agy", 'S', 4444);
    let sb_3004 = r#"{
        "pid": 3004,
        "sessionName": "✦ Input Session",
        "agyConversationId": "conv-3004",
        "state": "waiting",
        "agyWaitReason": "input",
        "cwd": "/tmp/app-d",
        "startTime": 4444,
        "updatedAt": "2026-12-25T21:59:00Z"
    }"#;
    std::fs::write(sb_dir.join("3004.json"), sb_3004).unwrap();

    // PID 3005: session-bridge-only "waiting" with agyWaitReason="ask_question" -> NeedsInput
    write_proc_entry(&proc_root, 3005, "agy", 'S', 5555);
    let sb_3005 = r#"{
        "pid": 3005,
        "sessionName": "✦ Ask Session",
        "agyConversationId": "conv-3005",
        "state": "waiting",
        "agyWaitReason": "ask_question",
        "cwd": "/tmp/app-e",
        "startTime": 5555,
        "updatedAt": "2026-12-25T21:59:00Z"
    }"#;
    std::fs::write(sb_dir.join("3005.json"), sb_3005).unwrap();

    let paths = DiscoveryPaths {
        hypersession_agents_dir: hs_dir,
        session_bridge_dir: sb_dir.clone(),
        proc_root,
        agy_summaries_db_path: None,
    };

    let discovered = discover_agents(&paths, &[]);
    assert_eq!(discovered.len(), 5);

    let a1 = discovered.iter().find(|d| d.pid == 3001).unwrap();
    assert_eq!(a1.source, DescriptorSource::Hypersession);
    assert_eq!(a1.status, AgentStatus::Running);
    assert_eq!(a1.session_id.as_deref(), Some("conv-3001"));
    assert_eq!(a1.session_name.as_deref(), Some("Working Session"));

    let a2 = discovered.iter().find(|d| d.pid == 3002).unwrap();
    assert_eq!(a2.source, DescriptorSource::Hypersession);
    assert_eq!(a2.status, AgentStatus::Running);

    let a3 = discovered.iter().find(|d| d.pid == 3003).unwrap();
    assert_eq!(a3.source, DescriptorSource::SessionBridge);
    assert_eq!(a3.status, AgentStatus::Completed);

    let a4 = discovered.iter().find(|d| d.pid == 3004).unwrap();
    assert_eq!(a4.source, DescriptorSource::SessionBridge);
    assert_eq!(a4.status, AgentStatus::NeedsInput);

    let a5 = discovered.iter().find(|d| d.pid == 3005).unwrap();
    assert_eq!(a5.source, DescriptorSource::SessionBridge);
    assert_eq!(a5.status, AgentStatus::NeedsInput);

    // Ensure session-bridge remains strictly read-only.
    assert_eq!(std::fs::read_to_string(sb_dir.join("3001.json")).unwrap(), sb_3001);
    assert_eq!(std::fs::read_to_string(sb_dir.join("3002.json")).unwrap(), sb_3002);
    assert_eq!(std::fs::read_to_string(sb_dir.join("3003.json")).unwrap(), sb_3003);
    assert_eq!(std::fs::read_to_string(sb_dir.join("3004.json")).unwrap(), sb_3004);
    assert_eq!(std::fs::read_to_string(sb_dir.join("3005.json")).unwrap(), sb_3005);
}

#[test]
fn discovery_restricts_session_bridge_needs_input_promotion_to_explicit_agy_input() {
    let dir = tempfile::tempdir().unwrap();
    let hs_dir = dir.path().join("hypersession-agents");
    let sb_dir = dir.path().join("session-bridge");
    let proc_root = dir.path().join("proc");
    std::fs::create_dir_all(&hs_dir).unwrap();
    std::fs::create_dir_all(&sb_dir).unwrap();
    std::fs::create_dir_all(&proc_root).unwrap();

    // PID 4001: omp descriptor must NOT be overwritten to NeedsInput by newer session-bridge "waiting"
    write_proc_entry(&proc_root, 4001, "omp", 'S', 4111);
    std::fs::write(
        hs_dir.join("4001.json"),
        r#"{
            "cli": "omp",
            "pid": 4001,
            "proc_start_time": 4111,
            "cwd": "/tmp/omp-app",
            "state": "idle",
            "updated_at": "2026-12-25T21:50:00Z"
        }"#,
    )
    .unwrap();
    std::fs::write(
        sb_dir.join("4001.json"),
        r#"{
            "pid": 4001,
            "state": "waiting",
            "cwd": "/tmp/omp-app",
            "startTime": 4111,
            "updatedAt": "2026-12-25T21:59:00Z"
        }"#,
    )
    .unwrap();

    // PID 4002: agy descriptor IS promoted to NeedsInput when agyWaitReason is "input"
    write_proc_entry(&proc_root, 4002, "agy", 'S', 4222);
    std::fs::write(
        hs_dir.join("4002.json"),
        r#"{
            "cli": "agy",
            "pid": 4002,
            "proc_start_time": 4222,
            "cwd": "/tmp/agy-input",
            "state": "idle",
            "updated_at": "2026-12-25T21:50:00Z"
        }"#,
    )
    .unwrap();
    std::fs::write(
        sb_dir.join("4002.json"),
        r#"{
            "pid": 4002,
            "state": "waiting",
            "agyWaitReason": "input",
            "cwd": "/tmp/agy-input",
            "startTime": 4222,
            "updatedAt": "2026-12-25T21:59:00Z"
        }"#,
    )
    .unwrap();

    // PID 4003: agy descriptor is NOT promoted to NeedsInput when agyWaitReason is omitted
    write_proc_entry(&proc_root, 4003, "agy", 'S', 4333);
    std::fs::write(
        hs_dir.join("4003.json"),
        r#"{
            "cli": "agy",
            "pid": 4003,
            "proc_start_time": 4333,
            "cwd": "/tmp/agy-no-reason",
            "state": "idle",
            "updated_at": "2026-12-25T21:50:00Z"
        }"#,
    )
    .unwrap();
    std::fs::write(
        sb_dir.join("4003.json"),
        r#"{
            "pid": 4003,
            "state": "waiting",
            "cwd": "/tmp/agy-no-reason",
            "startTime": 4333,
            "updatedAt": "2026-12-25T21:59:00Z"
        }"#,
    )
    .unwrap();

    let paths = DiscoveryPaths {
        hypersession_agents_dir: hs_dir,
        session_bridge_dir: sb_dir,
        proc_root,
        agy_summaries_db_path: None,
    };

    let discovered = discover_agents(&paths, &[]);
    assert_eq!(discovered.len(), 3);

    let omp = discovered.iter().find(|d| d.pid == 4001).unwrap();
    assert_eq!(omp.status, AgentStatus::Idle);

    let agy_input = discovered.iter().find(|d| d.pid == 4002).unwrap();
    assert_eq!(agy_input.status, AgentStatus::NeedsInput);

    let agy_no_reason = discovered.iter().find(|d| d.pid == 4003).unwrap();
    assert_eq!(agy_no_reason.status, AgentStatus::Idle);
}
