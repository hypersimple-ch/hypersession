use std::path::PathBuf;

use hypersession_core::{
    AppConfig, AttentionItem, AttentionReason, OrchestratorMessage, OrchestratorRole,
    PendingQuestion, QuestionOption, Store, StoreError, TurnSource, VoiceProvider, Agent,
    AgentCli, AgentStatus,
};

fn sample_agent(id: &str, cli: AgentCli, pid: u32, start_time: Option<u64>) -> Agent {
    Agent {
        id: id.into(),
        cli,
        name: format!("agent-{id}"),
        adopted: false,
        pid,
        proc_start_time: start_time,
        kitty_socket: Some("unix:/tmp/kitty-1".into()),
        kitty_window_id: Some(7),
        session_id: Some(format!("sess-{id}")),
        session_name: None,
        transcript_path: Some(PathBuf::from(format!("/tmp/{id}.jsonl"))),
        repo_path: PathBuf::from("/tmp/repo"),
        worktree_path: None,
        branch_name: Some("main".into()),
        model: Some("gpt-5".into()),
        status: AgentStatus::Running,
        previous_status: None,
        last_summary: Some("Working on auth".into()),
        needs_from_user: None,
        pending_question: None,
        last_turn_source: Some(TurnSource::Voice),
        last_cursor: Some("cursor-1".into()),
        created_at: "2026-12-24T00:00:00Z".into(),
        updated_at: "2026-12-24T00:00:00Z".into(),
    }
}

#[test]
fn store_enables_wal_and_persists_agents_with_live_uniqueness() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("nested").join("hypersession.db");
    let store = Store::open(&db_path).unwrap();

    assert_eq!(store.journal_mode().unwrap().to_ascii_lowercase(), "wal");

    let mut w1 = sample_agent("w1", AgentCli::Agy, 1001, Some(555_000));
    w1.pending_question = Some(PendingQuestion {
        request_id: "q1".into(),
        question: "Continue?".into(),
        options: vec![QuestionOption {
            id: "y".into(),
            label: "Yes".into(),
            description: None,
            selected: false,
        }],
        multi_select: false,
        questions: Vec::new(),
        current_index: 0,
        answered: Vec::new(),
        raw_html: None,
        created_at: "2026-12-24T00:00:01Z".into(),
    });
    store.upsert_agent(&w1).unwrap();

    let fetched = store.get_agent("w1").unwrap().unwrap();
    assert_eq!(fetched, w1);
    assert_eq!(store.list_agents(false).unwrap().len(), 1);

    // Duplicate live (cli, pid, proc_start_time) under a different ID must be rejected.
    let dup = sample_agent("w2", AgentCli::Agy, 1001, Some(555_000));
    let err = store.upsert_agent(&dup).unwrap_err();
    assert!(matches!(err, StoreError::DuplicateLiveAgent));

    // Once archived, a new live agent can reuse (cli, pid, proc_start_time) while preserving history.
    w1.status = AgentStatus::Archived;
    store.upsert_agent(&w1).unwrap();
    assert_eq!(store.list_agents(false).unwrap().len(), 0);
    assert_eq!(store.list_agents(true).unwrap().len(), 1);

    store.upsert_agent(&dup).unwrap();
    assert_eq!(store.list_agents(false).unwrap().len(), 1);
    assert_eq!(store.list_agents(true).unwrap().len(), 2);

    // Re-open from disk verifies persistence.
    drop(store);
    let reopened = Store::open(&db_path).unwrap();
    assert_eq!(reopened.list_agents(false).unwrap().len(), 1);
    assert_eq!(reopened.get_agent("w2").unwrap().unwrap().pid, 1001);
}

#[test]
fn store_persists_focus_attention_queue_ordering_and_orchestrator_history() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("state.db")).unwrap();

    assert_eq!(store.get_focus().unwrap(), None);
    let w1 = sample_agent("w1", AgentCli::Omp, 2001, Some(100));
    let w2 = sample_agent("w2", AgentCli::Agy, 2002, Some(200));
    store.upsert_agent(&w1).unwrap();
    store.upsert_agent(&w2).unwrap();

    store.set_focus(Some("w1")).unwrap();
    assert_eq!(store.get_focus().unwrap().as_deref(), Some("w1"));
    store.set_focus(None).unwrap();
    assert_eq!(store.get_focus().unwrap(), None);

    // Attention queue keeps insertion order (created_at, rowid) and upserts by agent_id.
    store
        .upsert_attention(&AttentionItem {
            id: "a1".into(),
            agent_id: "w1".into(),
            agent_name: "agent-w1".into(),
            reason: AttentionReason::Completed,
            summary: "Done first".into(),
            needs_from_user: None,
            created_at: "2026-12-24T00:00:01Z".into(),
            updated_at: "2026-12-24T00:00:01Z".into(),
        })
        .unwrap();
    store
        .upsert_attention(&AttentionItem {
            id: "a2".into(),
            agent_id: "w2".into(),
            agent_name: "agent-w2".into(),
            reason: AttentionReason::NeedsInput,
            summary: "Needs answer".into(),
            needs_from_user: Some("Pick env".into()),
            created_at: "2026-12-24T00:00:02Z".into(),
            updated_at: "2026-12-24T00:00:02Z".into(),
        })
        .unwrap();
    // Upserting w1 updates its item instead of duplicating.
    store
        .upsert_attention(&AttentionItem {
            id: "a1-new".into(),
            agent_id: "w1".into(),
            agent_name: "agent-w1".into(),
            reason: AttentionReason::Failed,
            summary: "Failed after retry".into(),
            needs_from_user: Some("Retry?".into()),
            created_at: "2026-12-24T00:00:03Z".into(),
            updated_at: "2026-12-24T00:00:03Z".into(),
        })
        .unwrap();

    let items = store.list_attention().unwrap();
    assert_eq!(items.len(), 2);
    // Urgency order: NeedsInput (w2) before Failed (w1).
    assert_eq!(items[0].agent_id, "w2");
    assert_eq!(items[0].reason, AttentionReason::NeedsInput);
    assert_eq!(items[1].agent_id, "w1");
    assert_eq!(items[1].reason, AttentionReason::Failed);
    assert_eq!(items[1].summary, "Failed after retry");

    assert!(store.remove_attention_for_agent("w2").unwrap());
    assert!(!store.remove_attention_for_agent("w2").unwrap());
    assert_eq!(store.list_attention().unwrap().len(), 1);

    // Orchestrator message history keeps chronological order and respects limit.
    let m1 = OrchestratorMessage {
        id: "m1".into(),
        role: OrchestratorRole::User,
        text: "Status?".into(),
        tool_name: None,
        tool_ok: None,
        provider: Some(VoiceProvider::Elevenlabs),
        created_at: "2026-12-24T00:00:01Z".into(),
        updated_at: "2026-12-24T00:00:01Z".into(),
    };
    let m2 = OrchestratorMessage {
        id: "m2".into(),
        role: OrchestratorRole::Tool,
        text: "list_agents".into(),
        tool_name: Some("list_agents".into()),
        tool_ok: Some(true),
        provider: Some(VoiceProvider::Elevenlabs),
        created_at: "2026-12-24T00:00:02Z".into(),
        updated_at: "2026-12-24T00:00:02Z".into(),
    };
    let m3 = OrchestratorMessage {
        id: "m3".into(),
        role: OrchestratorRole::Assistant,
        text: "Two agents running.".into(),
        tool_name: None,
        tool_ok: None,
        provider: Some(VoiceProvider::Elevenlabs),
        created_at: "2026-12-24T00:00:03Z".into(),
        updated_at: "2026-12-24T00:00:03Z".into(),
    };
    store.append_orchestrator_message(&m1).unwrap();
    store.append_orchestrator_message(&m2).unwrap();
    store.append_orchestrator_message(&m3).unwrap();

    let all = store.list_orchestrator_messages(10).unwrap();
    assert_eq!(all, vec![m1, m2.clone(), m3.clone()]);

    let recent = store.list_orchestrator_messages(2).unwrap();
    assert_eq!(recent, vec![m2, m3]);
}

#[test]
fn store_persists_all_settings_including_gemini_and_agent_defaults() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("settings.db");
    let sock_path = dir.path().join("hs.sock");
    let store = Store::open(&db_path).unwrap();

    assert!(!store.has_settings().unwrap());
    assert_eq!(store.load_settings(&db_path, &sock_path).unwrap(), None);

    let cfg = AppConfig {
        db_path: db_path.clone(),
        socket_path: sock_path.clone(),
        voice_provider: VoiceProvider::Gemini,
        voice_speed: 1.35,
        voice_idle_sleep_ms: 45_000,
        elevenlabs_api_key: Some("el-key".into()),
        elevenlabs_realtime_model: "el-model-custom".into(),
        elevenlabs_realtime_voice: "rachel".into(),
        elevenlabs_language: Some("fr".into()),
        elevenlabs_api_base_url: "https://api.eu.elevenlabs.io".into(),
        openai_api_key: Some("oa-key".into()),
        openai_realtime_model: "gpt-realtime-custom".into(),
        openai_realtime_voice: "alloy".into(),
        gemini_api_key: Some("gm-key".into()),
        gemini_live_model: "gemini-live-2".into(),
        gemini_live_voice: "Puck".into(),
        gemini_language: Some("fr-FR".into()),
        gemini_thinking_level: Some("medium".into()),
        gemini_custom_vocabulary: vec!["Kubernetes".into(), "PostgreSQL".into()],
        gemini_compression_trigger_tokens: 16_000,
        gemini_compression_target_tokens: 8_000,
        gemini_api_base_url: "https://custom.googleapis.com".into(),
        summarizer_api_url: "https://sum.example/v1/chat/completions".into(),
        summarizer_api_key: Some("sum-key".into()),
        summarizer_model: "sum-model-1".into(),
        project_roots: vec![PathBuf::from("/tmp/root-a"), PathBuf::from("/tmp/root-b")],
        default_agent_cli: AgentCli::Agy,
        default_agent_model: Some("gemini-4-neon-high".into()),
        tui_focus_shortcut: "super+home".into(),
    };

    store.save_settings(&cfg).unwrap();
    assert!(store.has_settings().unwrap());

    drop(store);
    let reopened = Store::open(&db_path).unwrap();
    assert!(reopened.has_settings().unwrap());
    let loaded = reopened
        .load_settings(&db_path, &sock_path)
        .unwrap()
        .expect("settings should be present");
    assert_eq!(loaded, cfg);

    // Clearing optional fields and project_roots must persist as None / empty Vec.
    let mut cleared = cfg.clone();
    cleared.elevenlabs_api_key = None;
    cleared.elevenlabs_language = None;
    cleared.openai_api_key = None;
    cleared.gemini_api_key = None;
    cleared.gemini_language = None;
    cleared.gemini_thinking_level = None;
    cleared.gemini_custom_vocabulary = Vec::new();
    cleared.summarizer_api_key = None;
    cleared.default_agent_model = None;
    cleared.project_roots = Vec::new();
    reopened.save_settings(&cleared).unwrap();

    let reloaded = reopened
        .load_settings(&db_path, &sock_path)
        .unwrap()
        .expect("settings should still be present");
    assert_eq!(reloaded, cleared);
    assert_eq!(reopened.load_project_roots().unwrap(), Some(Vec::new()));
}

#[test]
fn bootstrap_migrates_legacy_dotenv_and_env_once_then_reads_strictly_from_sqlite() {
    use std::collections::HashMap;

    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("app.db");
    let sock_path = dir.path().join("app.sock");
    let cwd_dotenv = dir.path().join("cwd.env");
    let xdg_dotenv = dir.path().join("xdg.env");

    // Precedence: process_env > cwd_dotenv > xdg_dotenv.
    // DB_PATH / HYPERSESSION_SOCKET in legacy files must NOT override runtime bootstrap paths.
    std::fs::write(
        &xdg_dotenv,
        "VOICE_PROVIDER=openai\nOPENAI_API_KEY=xdg-oa-key\nGEMINI_API_KEY=xdg-gm-key\nGEMINI_LIVE_VOICE=Charon\nDEFAULT_AGENT_CLI=agy\n",
    )
    .unwrap();
    std::fs::write(
        &cwd_dotenv,
        "DB_PATH=/ignored/from-cwd.db\nHYPERSESSION_SOCKET=/ignored/from-cwd.sock\nOPENAI_API_KEY=cwd-oa-key\nPROJECT_ROOTS=/tmp/cwd-root\n",
    )
    .unwrap();

    let mut proc_env = HashMap::new();
    proc_env.insert("VOICE_PROVIDER".into(), "gemini".into());
    proc_env.insert("VOICE_SPEED".into(), "1.3".into());
    proc_env.insert("DEFAULT_AGENT_MODEL".into(), "gemini-4-neon-medium".into());

    let store = Store::open(&db_path).unwrap();
    let cfg = AppConfig::bootstrap_from_store(
        &store,
        db_path.clone(),
        sock_path.clone(),
        &[cwd_dotenv.clone(), xdg_dotenv.clone()],
        &proc_env,
    )
    .unwrap();

    assert_eq!(cfg.db_path, db_path);
    assert_eq!(cfg.socket_path, sock_path);
    assert_eq!(cfg.voice_provider, VoiceProvider::Gemini);
    assert!((cfg.voice_speed - 1.3).abs() < f32::EPSILON);
    assert_eq!(cfg.openai_api_key.as_deref(), Some("cwd-oa-key"));
    assert_eq!(cfg.gemini_api_key.as_deref(), Some("xdg-gm-key"));
    assert_eq!(cfg.gemini_live_voice, "Charon");
    assert_eq!(cfg.project_roots, vec![PathBuf::from("/tmp/cwd-root")]);
    assert_eq!(cfg.default_agent_cli, AgentCli::Agy);
    assert_eq!(
        cfg.default_agent_model.as_deref(),
        Some("gemini-4-neon-medium")
    );

    // Clear an optional key in SQLite, mutate both .env files, and pass different env vars.
    let mut updated = cfg.clone();
    updated.gemini_api_key = None;
    updated.voice_provider = VoiceProvider::Openai;
    store.save_settings(&updated).unwrap();

    std::fs::write(
        &cwd_dotenv,
        "VOICE_PROVIDER=elevenlabs\nELEVENLABS_API_KEY=should-not-import\nGEMINI_API_KEY=should-not-reimport\nPROJECT_ROOTS=/tmp/never\n",
    )
    .unwrap();
    let mut new_env = HashMap::new();
    new_env.insert("VOICE_PROVIDER".into(), "elevenlabs".into());
    new_env.insert("GEMINI_API_KEY".into(), "env-should-not-reimport".into());
    new_env.insert("DEFAULT_AGENT_CLI".into(), "omp".into());

    let second = AppConfig::bootstrap_from_store(
        &store,
        db_path.clone(),
        sock_path.clone(),
        &[cwd_dotenv, xdg_dotenv],
        &new_env,
    )
    .unwrap();

    assert_eq!(second.voice_provider, VoiceProvider::Openai);
    assert_eq!(second.gemini_api_key, None);
    assert_eq!(second.elevenlabs_api_key, None);
    assert_eq!(second.project_roots, vec![PathBuf::from("/tmp/cwd-root")]);
    assert_eq!(second.default_agent_cli, AgentCli::Agy);
    assert_eq!(
        second.default_agent_model.as_deref(),
        Some("gemini-4-neon-medium")
    );
}

#[test]
fn load_settings_uses_defaults_for_missing_keys_in_partial_table() {
    use std::collections::HashMap;

    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("partial.db");
    let sock_path = dir.path().join("partial.sock");

    let mut entries = HashMap::new();
    entries.insert("voice_provider".into(), Some("openai".into()));
    let cfg = AppConfig::from_settings_entries(db_path, sock_path, &entries).unwrap();
    assert_eq!(cfg.voice_provider, VoiceProvider::Openai);
    assert_eq!(cfg.voice_idle_sleep_ms, 15_000);
    assert_eq!(cfg.gemini_live_model, "gemini-live-1");
    assert_eq!(cfg.gemini_live_voice, "Kore");
    assert_eq!(
        cfg.gemini_api_base_url,
        "https://generativelanguage.googleapis.com"
    );
    assert_eq!(cfg.default_agent_cli, AgentCli::Omp);
    assert_eq!(cfg.default_agent_model, None);
    assert_eq!(cfg.gemini_thinking_level.as_deref(), Some("low"));
    assert_eq!(cfg.gemini_compression_trigger_tokens, 24_000);
    assert_eq!(cfg.gemini_compression_target_tokens, 12_000);
}

#[test]
fn load_default_agent_settings_parses_case_insensitive_cli() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("case.db");
    let store = Store::open(&db_path).unwrap();
    let conn = rusqlite::Connection::open(&db_path).unwrap();

    conn.execute(
        "INSERT INTO settings (key, value) VALUES ('default_agent_cli', 'AGY')",
        [],
    )
    .unwrap();
    let (cli, model) = store.load_default_agent_settings().unwrap();
    assert_eq!(cli, Some(AgentCli::Agy));
    assert_eq!(model, None);

    conn.execute(
        "UPDATE settings SET value = '  OmP  ' WHERE key = 'default_agent_cli'",
        [],
    )
    .unwrap();
    let (cli, model) = store.load_default_agent_settings().unwrap();
    assert_eq!(cli, Some(AgentCli::Omp));
    assert_eq!(model, None);
}

#[test]
fn store_persists_orchestrator_history_summary_cursor_and_messages_since() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("summary.db")).unwrap();

    assert_eq!(store.get_orchestrator_history_summary().unwrap(), None);

    for i in 1..=5 {
        store
            .append_orchestrator_message(&OrchestratorMessage {
                id: format!("m{i}"),
                role: if i % 2 == 1 {
                    OrchestratorRole::User
                } else {
                    OrchestratorRole::Assistant
                },
                text: format!("msg {i}"),
                tool_name: None,
                tool_ok: None,
                provider: Some(VoiceProvider::Gemini),
                created_at: format!("2026-12-24T00:00:0{i}Z"),
                updated_at: format!("2026-12-24T00:00:0{i}Z"),
            })
            .unwrap();
    }

    // None cursor falls back to full tail up to limit.
    let all = store.list_orchestrator_messages_since(None, 10).unwrap();
    assert_eq!(all.len(), 5);
    assert_eq!(all[0].id, "m1");
    assert_eq!(all[4].id, "m5");

    // Missing cursor falls back to list_orchestrator_messages(limit).
    let missing = store
        .list_orchestrator_messages_since(Some("nonexistent"), 2)
        .unwrap();
    assert_eq!(
        missing.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        vec!["m4", "m5"]
    );

    // Persist summary + cursor atomically.
    store
        .set_orchestrator_history_summary("Discussed auth and billing.", "m2")
        .unwrap();
    let (summary, cursor) = store
        .get_orchestrator_history_summary()
        .unwrap()
        .expect("summary and cursor present");
    assert_eq!(summary, "Discussed auth and billing.");
    assert_eq!(cursor, "m2");

    let since = store
        .list_orchestrator_messages_since(Some(&cursor), 10)
        .unwrap();
    assert_eq!(
        since.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        vec!["m3", "m4", "m5"]
    );

    // Limit returns the newest `limit` messages strictly after cursor, oldest to newest.
    let limited = store
        .list_orchestrator_messages_since(Some(&cursor), 2)
        .unwrap();
    assert_eq!(
        limited.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        vec!["m4", "m5"]
    );

    // Update summary and advance cursor.
    store
        .set_orchestrator_history_summary("Updated rolling summary.", "m4")
        .unwrap();
    let (summary2, cursor2) = store.get_orchestrator_history_summary().unwrap().unwrap();
    assert_eq!(summary2, "Updated rolling summary.");
    assert_eq!(cursor2, "m4");
    let since2 = store
        .list_orchestrator_messages_since(Some(&cursor2), 10)
        .unwrap();
    assert_eq!(
        since2.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        vec!["m5"]
    );
}

#[test]
fn store_list_recent_project_paths_deduplicates_orders_and_limits() {
    let store = Store::open_in_memory().unwrap();

    // Limit Some(0) returns empty immediately.
    assert_eq!(
        store.list_recent_project_paths(Some(0)).unwrap(),
        Vec::<PathBuf>::new()
    );

    let mut a1 = sample_agent("a1", AgentCli::Agy, 101, Some(1));
    a1.repo_path = PathBuf::from("/tmp/proj-alpha");
    a1.status = AgentStatus::Archived;
    a1.created_at = "2026-12-24T01:00:00Z".into();
    a1.updated_at = "2026-12-24T01:00:00Z".into();

    let mut a2 = sample_agent("a2", AgentCli::Agy, 102, Some(2));
    a2.repo_path = PathBuf::from("/tmp/proj-beta");
    a2.status = AgentStatus::Running;
    a2.created_at = "2026-12-24T02:00:00Z".into();
    a2.updated_at = "2026-12-24T02:00:00Z".into();

    // Newer archived agent on alpha promotes alpha above beta.
    let mut a3 = sample_agent("a3", AgentCli::Omp, 103, Some(3));
    a3.repo_path = PathBuf::from("/tmp/proj-alpha");
    a3.status = AgentStatus::Archived;
    a3.created_at = "2026-12-24T03:00:00Z".into();
    a3.updated_at = "2026-12-24T03:00:00Z".into();

    let mut a4 = sample_agent("a4", AgentCli::Agy, 104, Some(4));
    a4.repo_path = PathBuf::from("/tmp/proj-gamma");
    a4.status = AgentStatus::Idle;
    a4.created_at = "2026-12-24T04:00:00Z".into();
    a4.updated_at = "2026-12-24T04:00:00Z".into();

    // Empty / whitespace repo_path must be ignored.
    let mut a5 = sample_agent("a5", AgentCli::Agy, 105, Some(5));
    a5.repo_path = PathBuf::from("   ");
    a5.created_at = "2026-12-24T05:00:00Z".into();
    a5.updated_at = "2026-12-24T05:00:00Z".into();

    for a in [&a1, &a2, &a3, &a4, &a5] {
        store.upsert_agent(a).unwrap();
    }

    assert_eq!(
        store.list_recent_project_paths(Some(0)).unwrap(),
        Vec::<PathBuf>::new()
    );
    assert_eq!(
        store.list_recent_project_paths(None).unwrap(),
        vec![
            PathBuf::from("/tmp/proj-gamma"),
            PathBuf::from("/tmp/proj-alpha"),
            PathBuf::from("/tmp/proj-beta"),
        ]
    );
    assert_eq!(
        store.list_recent_project_paths(Some(10)).unwrap(),
        vec![
            PathBuf::from("/tmp/proj-gamma"),
            PathBuf::from("/tmp/proj-alpha"),
            PathBuf::from("/tmp/proj-beta"),
        ]
    );
    assert_eq!(
        store.list_recent_project_paths(Some(2)).unwrap(),
        vec![
            PathBuf::from("/tmp/proj-gamma"),
            PathBuf::from("/tmp/proj-alpha"),
        ]
    );
}

#[test]
fn session_name_round_trips_and_migrates_legacy_agents_table() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("legacy.db");

    // Create a legacy `agents` table without `session_name`.
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE agents (
                id TEXT PRIMARY KEY,
                cli TEXT NOT NULL,
                name TEXT NOT NULL,
                adopted INTEGER NOT NULL DEFAULT 0,
                pid INTEGER NOT NULL,
                proc_start_time INTEGER,
                kitty_socket TEXT,
                kitty_window_id INTEGER,
                session_id TEXT,
                transcript_path TEXT,
                repo_path TEXT NOT NULL,
                worktree_path TEXT,
                branch_name TEXT,
                model TEXT,
                status TEXT NOT NULL,
                last_summary TEXT,
                needs_from_user TEXT,
                pending_question_json TEXT,
                last_turn_source TEXT,
                last_cursor TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            "#,
        )
        .unwrap();
    }

    let store = Store::open(&db_path).unwrap();
    let mut agent = sample_agent("w-sess", AgentCli::Agy, 5555, Some(999));
    agent.session_name = Some("Improve TUI".into());
    store.upsert_agent(&agent).unwrap();

    let fetched = store.get_agent("w-sess").unwrap().unwrap();
    assert_eq!(fetched.session_name.as_deref(), Some("Improve TUI"));

    let listed = store.list_agents(false).unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].session_name.as_deref(), Some("Improve TUI"));
}

#[test]
fn pending_question_multi_roundtrip_and_legacy_json_deserialization() {
    use hypersession_core::QuestionItem;

    // Legacy single-question JSON (without questions / current_index / answered) must deserialize.
    let legacy_json = r#"{
        "request_id": "legacy-1",
        "question": "Continue?",
        "options": [{"id": "y", "label": "Yes"}],
        "multi_select": false,
        "created_at": "2026-12-24T00:00:00Z"
    }"#;
    let mut legacy: PendingQuestion = serde_json::from_str(legacy_json).unwrap();
    assert_eq!(legacy.total_questions(), 1);
    assert_eq!(legacy.current_index, 0);
    assert!(legacy.questions.is_empty());
    assert!(legacy.answered.is_empty());
    assert!(!legacy.is_multi_question());
    assert!(!legacy.advance("Yes".into()));
    assert_eq!(legacy.current_index, 1);
    assert_eq!(legacy.answered, vec!["Yes"]);

    // Multi-question round-trip through SQLite.
    let store = Store::open_in_memory().unwrap();
    let mut agent = sample_agent("w-mq", AgentCli::Agy, 2001, Some(777));
    agent.pending_question = Some(PendingQuestion {
        request_id: "mq-1".into(),
        question: "Which DB?".into(),
        options: vec![
            QuestionOption {
                id: "pg".into(),
                label: "Postgres".into(),
                description: None,
                selected: false,
            },
            QuestionOption {
                id: "sq".into(),
                label: "SQLite".into(),
                description: None,
                selected: false,
            },
        ],
        multi_select: false,
        questions: vec![
            QuestionItem {
                id: Some("db".into()),
                header: Some("DB".into()),
                question: "Which DB?".into(),
                options: vec![
                    QuestionOption {
                        id: "pg".into(),
                        label: "Postgres".into(),
                        description: None,
                        selected: false,
                    },
                    QuestionOption {
                        id: "sq".into(),
                        label: "SQLite".into(),
                        description: None,
                        selected: false,
                    },
                ],
                multi_select: false,
                recommended: Some(0),
            },
            QuestionItem {
                id: Some("features".into()),
                header: Some("Features".into()),
                question: "Which features?".into(),
                options: vec![
                    QuestionOption {
                        id: "auth".into(),
                        label: "Auth".into(),
                        description: None,
                        selected: false,
                    },
                    QuestionOption {
                        id: "cache".into(),
                        label: "Cache".into(),
                        description: None,
                        selected: false,
                    },
                ],
                multi_select: true,
                recommended: None,
            },
        ],
        current_index: 0,
        answered: Vec::new(),
        raw_html: None,
        created_at: "2026-12-25T00:00:00Z".into(),
    });
    store.upsert_agent(&agent).unwrap();
    let loaded = store.get_agent("w-mq").unwrap().unwrap();
    let pq = loaded.pending_question.unwrap();
    assert!(pq.is_multi_question());
    assert_eq!(pq.total_questions(), 2);
    assert_eq!(pq.remaining_count(), 2);
    let rendered = pq.format_remaining_for_context();
    assert!(rendered.contains("Q1/2 [active]: [DB] Which DB?"));
    assert!(rendered.contains("1. Postgres (Recommended)"));
    assert!(rendered.contains("Q2/2 [multi-select]: [Features] Which features?"));
}

#[test]
fn attention_queue_supports_idle_orders_by_urgency_then_fifo_and_preserves_same_tier_timestamp() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("state.db")).unwrap();

    // AttentionReason::Idle round-trips cleanly.
    assert_eq!(AttentionReason::Idle.as_str(), "idle");
    assert_eq!(AttentionReason::parse("idle"), Some(AttentionReason::Idle));

    for (id, pid) in [
        ("a-idle", 3001),
        ("a-comp-1", 3002),
        ("a-comp-2", 3003),
        ("a-fail", 3004),
        ("a-input-1", 3005),
        ("a-input-2", 3006),
    ] {
        store
            .upsert_agent(&sample_agent(id, AgentCli::Omp, pid, Some(pid as u64)))
            .unwrap();
    }

    // Insert intentionally out of urgency order, with oldest timestamps on lower tiers.
    let seed = [
        ("id1", "a-idle", AttentionReason::Idle, "2026-12-25T00:00:01Z"),
        ("id2", "a-comp-2", AttentionReason::Completed, "2026-12-25T00:00:03Z"),
        ("id3", "a-comp-1", AttentionReason::Completed, "2026-12-25T00:00:02Z"),
        ("id4", "a-fail", AttentionReason::Failed, "2026-12-25T00:00:04Z"),
        ("id5", "a-input-2", AttentionReason::NeedsInput, "2026-12-25T00:00:06Z"),
        ("id6", "a-input-1", AttentionReason::NeedsInput, "2026-12-25T00:00:05Z"),
    ];
    for (id, agent_id, reason, ts) in seed {
        store
            .upsert_attention(&AttentionItem {
                id: id.into(),
                agent_id: agent_id.into(),
                agent_name: agent_id.into(),
                reason,
                summary: format!("{agent_id} summary"),
                needs_from_user: None,
                created_at: ts.into(),
                updated_at: ts.into(),
            })
            .unwrap();
    }

    let ordered = store.list_attention().unwrap();
    let ids: Vec<&str> = ordered.iter().map(|i| i.agent_id.as_str()).collect();
    assert_eq!(
        ids,
        vec![
            "a-input-1",
            "a-input-2",
            "a-fail",
            "a-comp-1",
            "a-comp-2",
            "a-idle",
        ]
    );

    // Updating an Agent while staying in the same urgency tier preserves created_at (FIFO stability).
    store
        .upsert_attention(&AttentionItem {
            id: "id6-refresh".into(),
            agent_id: "a-input-1".into(),
            agent_name: "a-input-1".into(),
            reason: AttentionReason::NeedsInput,
            summary: "Follow-up question 2/2".into(),
            needs_from_user: Some("Pick option".into()),
            created_at: "2026-12-25T00:01:00Z".into(),
            updated_at: "2026-12-25T00:01:00Z".into(),
        })
        .unwrap();

    let after_same_tier = store.list_attention().unwrap();
    let ids_after_same_tier: Vec<&str> =
        after_same_tier.iter().map(|i| i.agent_id.as_str()).collect();
    assert_eq!(ids_after_same_tier[0], "a-input-1");
    assert_eq!(ids_after_same_tier[1], "a-input-2");
    assert_eq!(after_same_tier[0].created_at, "2026-12-25T00:00:05Z");
    assert_eq!(after_same_tier[0].updated_at, "2026-12-25T00:01:00Z");
    assert_eq!(after_same_tier[0].summary, "Follow-up question 2/2");

    // Moving an Agent to a different urgency tier updates created_at to the new tier timestamp.
    store
        .upsert_attention(&AttentionItem {
            id: "id1-escalated".into(),
            agent_id: "a-idle".into(),
            agent_name: "a-idle".into(),
            reason: AttentionReason::Failed,
            summary: "Crashed".into(),
            needs_from_user: None,
            created_at: "2026-12-25T00:02:00Z".into(),
            updated_at: "2026-12-25T00:02:00Z".into(),
        })
        .unwrap();

    let after_tier_change = store.list_attention().unwrap();
    let ids_after_tier_change: Vec<&str> =
        after_tier_change.iter().map(|i| i.agent_id.as_str()).collect();
    assert_eq!(
        ids_after_tier_change,
        vec![
            "a-input-1",
            "a-input-2",
            "a-fail",
            "a-idle",
            "a-comp-1",
            "a-comp-2",
        ]
    );
    let escalated = after_tier_change
        .iter()
        .find(|i| i.agent_id == "a-idle")
        .unwrap();
    assert_eq!(escalated.created_at, "2026-12-25T00:02:00Z");
}

#[test]
fn store_persists_interrupted_status_previous_status_migration_and_attention_order() {
    use hypersession_core::AgentEvent;

    assert_eq!(AgentStatus::Interrupted.as_str(), "interrupted");
    assert_eq!(AgentStatus::parse("interrupted"), Some(AgentStatus::Interrupted));
    assert_eq!(AttentionReason::Interrupted.as_str(), "interrupted");
    assert_eq!(
        AttentionReason::parse("interrupted"),
        Some(AttentionReason::Interrupted)
    );

    // Shutdown defaults clean to false when omitted in JSON.
    let ev: AgentEvent =
        serde_json::from_str(r#"{"type":"shutdown","cli":"omp","pid":42}"#).unwrap();
    assert_eq!(
        ev,
        AgentEvent::Shutdown {
            cli: AgentCli::Omp,
            pid: 42,
            clean: false,
        }
    );

    // Simulate a legacy DB without previous_status and with the old idx_agents_live_unique.
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("legacy.db");
    {
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE agents (
                id TEXT PRIMARY KEY,
                cli TEXT NOT NULL,
                name TEXT NOT NULL,
                adopted INTEGER NOT NULL DEFAULT 0,
                pid INTEGER NOT NULL,
                proc_start_time INTEGER,
                kitty_socket TEXT,
                kitty_window_id INTEGER,
                session_id TEXT,
                session_name TEXT,
                transcript_path TEXT,
                repo_path TEXT NOT NULL,
                worktree_path TEXT,
                branch_name TEXT,
                model TEXT,
                status TEXT NOT NULL,
                last_summary TEXT,
                needs_from_user TEXT,
                pending_question_json TEXT,
                last_turn_source TEXT,
                last_cursor TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            CREATE UNIQUE INDEX idx_agents_live_unique
                ON agents (cli, pid, COALESCE(proc_start_time, -1))
                WHERE status != 'archived';
            INSERT INTO agents (
                id, cli, name, adopted, pid, proc_start_time, repo_path, status, created_at, updated_at
            ) VALUES (
                'old-1', 'agy', 'Legacy', 0, 7777, 12345, '/tmp/repo', 'interrupted',
                '2026-12-25T00:00:00Z', '2026-12-25T00:00:00Z'
            );
            "#,
        )
        .unwrap();
    }

    // Opening twice confirms idempotent migration.
    let store = Store::open(&db_path).unwrap();
    drop(store);
    let store = Store::open(&db_path).unwrap();

    let legacy = store.get_agent("old-1").unwrap().unwrap();
    assert_eq!(legacy.status, AgentStatus::Interrupted);
    assert_eq!(legacy.previous_status, None);

    // Interrupted rows are excluded from idx_agents_live_unique so a reused PID is allowed.
    let mut reused = sample_agent("new-1", AgentCli::Agy, 7777, Some(12345));
    reused.previous_status = Some(AgentStatus::Running);
    store.upsert_agent(&reused).unwrap();
    assert_eq!(
        store.get_agent("new-1").unwrap().unwrap().previous_status,
        Some(AgentStatus::Running)
    );
    // Interrupted agents remain visible in non-archived listings.
    let non_archived: Vec<String> = store
        .list_agents(false)
        .unwrap()
        .into_iter()
        .map(|a| a.id)
        .collect();
    assert!(non_archived.contains(&"old-1".to_string()));
    assert!(non_archived.contains(&"new-1".to_string()));

    // ADR-0008 urgency order: needs_input (0), failed (1), interrupted (2), completed (3), idle (4).
    for (id, reason, ts) in [
        ("u-idle", AttentionReason::Idle, "2026-12-25T00:00:01Z"),
        ("u-comp", AttentionReason::Completed, "2026-12-25T00:00:02Z"),
        ("u-int", AttentionReason::Interrupted, "2026-12-25T00:00:03Z"),
        ("u-fail", AttentionReason::Failed, "2026-12-25T00:00:04Z"),
        ("u-in", AttentionReason::NeedsInput, "2026-12-25T00:00:05Z"),
    ] {
        store
            .upsert_attention(&AttentionItem {
                id: format!("att-{id}"),
                agent_id: id.into(),
                agent_name: id.into(),
                reason,
                summary: id.into(),
                needs_from_user: None,
                created_at: ts.into(),
                updated_at: ts.into(),
            })
            .unwrap();
    }
    let ordered: Vec<String> = store
        .list_attention()
        .unwrap()
        .into_iter()
        .map(|i| i.agent_id)
        .collect();
    assert_eq!(ordered, vec!["u-in", "u-fail", "u-int", "u-comp", "u-idle"]);
}
