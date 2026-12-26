use std::path::PathBuf;

use hypersession_core::{
    Agent, AgentCli, AgentStatus, AppConfig, AttentionReason, OrchestratorMessage,
    OrchestratorRole, PendingQuestion, QuestionOption, Store, StoreError, TurnSource,
    VoiceProvider,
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
        effort: None,
        status: AgentStatus::Running,
        previous_status: None,
        attention_since: None,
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
    // Attention queue is derived from waiting Agents (not Running or Archived).
    let mut w1 = sample_agent("w1", AgentCli::Omp, 2001, Some(100));
    w1.status = AgentStatus::Completed;
    w1.last_summary = Some("Done first".into());
    w1.updated_at = "2026-12-24T00:00:01Z".into();
    let mut w2 = sample_agent("w2", AgentCli::Agy, 2002, Some(200));
    w2.status = AgentStatus::NeedsInput;
    w2.last_summary = Some("Needs answer".into());
    w2.needs_from_user = Some("Pick env".into());
    w2.updated_at = "2026-12-24T00:00:02Z".into();
    store.upsert_agent(&w1).unwrap();
    store.upsert_agent(&w2).unwrap();

    store.set_focus(Some("w1")).unwrap();
    assert_eq!(store.get_focus().unwrap().as_deref(), Some("w1"));
    store.set_focus(None).unwrap();
    assert_eq!(store.get_focus().unwrap(), None);

    // Updating w1 to Failed changes its urgency tier and attention_since.
    w1.status = AgentStatus::Failed;
    w1.last_summary = Some("Failed after retry".into());
    w1.needs_from_user = Some("Retry?".into());
    w1.updated_at = "2026-12-24T00:00:03Z".into();
    store.upsert_agent(&w1).unwrap();

    let items = store.list_attention().unwrap();
    assert_eq!(items.len(), 2);
    // Urgency order: NeedsInput (w2) before Failed (w1).
    assert_eq!(items[0].agent_id, "w2");
    assert_eq!(items[0].reason, AttentionReason::NeedsInput);
    assert_eq!(items[1].agent_id, "w1");
    assert_eq!(items[1].reason, AttentionReason::Failed);
    assert_eq!(items[1].summary, "Failed after retry");
    assert_eq!(items[1].created_at, "2026-12-24T00:00:03Z");

    // Transitioning w2 back to Running clears attention_since and removes it from the derived queue.
    w2.status = AgentStatus::Running;
    w2.updated_at = "2026-12-24T00:00:04Z".into();
    store.upsert_agent(&w2).unwrap();
    assert_eq!(store.get_agent("w2").unwrap().unwrap().attention_since, None);
    assert_eq!(store.list_attention().unwrap().len(), 1);
    assert_eq!(store.list_attention().unwrap()[0].agent_id, "w1");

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
        chrome_bin: None,
        chrome_socket_path: dir.path().join("hypersession-chrome.sock"),
        voice_provider: VoiceProvider::Gemini,
        voice_speed: 1.35,
        voice_idle_sleep_ms: 45_000,
        elevenlabs_api_key: Some("el-key".into()),
        elevenlabs_realtime_model: "el-model-custom".into(),
        elevenlabs_realtime_voice: "rachel".into(),
        elevenlabs_language: Some("fr".into()),
        elevenlabs_turn_eagerness: "medium".into(),
        elevenlabs_api_base_url: "https://api.eu.elevenlabs.io".into(),
        openai_api_key: Some("oa-key".into()),
        openai_realtime_model: "gpt-realtime-custom".into(),
        openai_realtime_voice: "alloy".into(),
        gemini_api_key: Some("gm-key".into()),
        gemini_live_model: "gemini-live-2".into(),
        gemini_live_voice: "Puck".into(),
        gemini_language: Some("fr-FR".into()),
        gemini_thinking_level: Some("medium".into()),
        gemini_vad_silence_duration_ms: 700,
        gemini_custom_vocabulary: vec!["Kubernetes".into(), "PostgreSQL".into()],
        gemini_compression_trigger_tokens: 16_000,
        gemini_compression_target_tokens: 8_000,
        gemini_api_base_url: "https://custom.googleapis.com".into(),
        summarizer_api_url: "https://sum.example/v1/chat/completions".into(),
        summarizer_api_key: Some("sum-key".into()),
        summarizer_model: "sum-model-1".into(),
        prompt_clarification_mode: hypersession_core::PromptClarificationMode::Supervisor,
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
    assert_eq!(cfg.gemini_vad_silence_duration_ms, 1_000);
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

    // Insert intentionally out of urgency order, with oldest timestamps on lower tiers.
    let seed = [
        ("a-idle", 3001, AgentStatus::Idle, "2026-12-25T00:00:01Z"),
        ("a-comp-2", 3003, AgentStatus::Completed, "2026-12-25T00:00:03Z"),
        ("a-comp-1", 3002, AgentStatus::Completed, "2026-12-25T00:00:02Z"),
        ("a-fail", 3004, AgentStatus::Failed, "2026-12-25T00:00:04Z"),
        ("a-input-2", 3006, AgentStatus::NeedsInput, "2026-12-25T00:00:06Z"),
        ("a-input-1", 3005, AgentStatus::NeedsInput, "2026-12-25T00:00:05Z"),
    ];
    for (agent_id, pid, status, ts) in seed {
        let mut agent = sample_agent(agent_id, AgentCli::Omp, pid, Some(pid as u64));
        agent.status = status;
        agent.last_summary = Some(format!("{agent_id} summary"));
        agent.updated_at = ts.into();
        store.upsert_agent(&agent).unwrap();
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

    // Updating an Agent while staying in the same urgency tier preserves attention_since (FIFO stability).
    let mut input1 = store.get_agent("a-input-1").unwrap().unwrap();
    input1.last_summary = Some("Follow-up question 2/2".into());
    input1.needs_from_user = Some("Pick option".into());
    input1.updated_at = "2026-12-25T00:01:00Z".into();
    store.upsert_agent(&input1).unwrap();

    let after_same_tier = store.list_attention().unwrap();
    let ids_after_same_tier: Vec<&str> =
        after_same_tier.iter().map(|i| i.agent_id.as_str()).collect();
    assert_eq!(ids_after_same_tier[0], "a-input-1");
    assert_eq!(ids_after_same_tier[1], "a-input-2");
    assert_eq!(after_same_tier[0].created_at, "2026-12-25T00:00:05Z");
    assert_eq!(after_same_tier[0].updated_at, "2026-12-25T00:01:00Z");
    assert_eq!(after_same_tier[0].summary, "Follow-up question 2/2");

    // Moving an Agent to a different urgency tier resets attention_since to the new updated_at,
    // even if the caller did not manually clear agent.attention_since.
    let mut idle = store.get_agent("a-idle").unwrap().unwrap();
    assert_eq!(idle.attention_since.as_deref(), Some("2026-12-25T00:00:01Z"));
    idle.status = AgentStatus::Failed;
    idle.last_summary = Some("Crashed".into());
    idle.updated_at = "2026-12-25T00:02:00Z".into();
    store.upsert_agent(&idle).unwrap();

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
    for (id, pid, status, ts) in [
        ("u-idle", 9001, AgentStatus::Idle, "2026-12-25T00:00:01Z"),
        ("u-comp", 9002, AgentStatus::Completed, "2026-12-25T00:00:02Z"),
        ("u-int", 9003, AgentStatus::Interrupted, "2026-12-25T00:00:03Z"),
        ("u-fail", 9004, AgentStatus::Failed, "2026-12-25T00:00:04Z"),
        ("u-in", 9005, AgentStatus::NeedsInput, "2026-12-25T00:00:05Z"),
    ] {
        let mut agent = sample_agent(id, AgentCli::Omp, pid, Some(pid as u64));
        agent.status = status;
        agent.last_summary = Some(id.into());
        agent.updated_at = ts.into();
        store.upsert_agent(&agent).unwrap();
    }
    let ordered: Vec<String> = store
        .list_attention()
        .unwrap()
        .into_iter()
        .map(|i| i.agent_id)
        .collect();
    assert_eq!(
        ordered,
        vec!["u-in", "u-fail", "old-1", "u-int", "u-comp", "u-idle"]
    );
}

#[test]
fn store_migrates_legacy_attention_queue_backfills_attention_since_and_drops_table() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("legacy_aq.db");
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
                previous_status TEXT,
                last_summary TEXT,
                needs_from_user TEXT,
                pending_question_json TEXT,
                last_turn_source TEXT,
                last_cursor TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            CREATE TABLE attention_queue (
                id TEXT PRIMARY KEY,
                agent_id TEXT NOT NULL UNIQUE,
                agent_name TEXT NOT NULL,
                reason TEXT NOT NULL,
                summary TEXT NOT NULL,
                needs_from_user TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            INSERT INTO agents (
                id, cli, name, adopted, pid, repo_path, status, last_summary, created_at, updated_at
            ) VALUES
                ('a-backfill', 'omp', 'Backfill', 0, 101, '/tmp/r', 'completed', 'Done', '2026-12-20T00:00:00Z', '2026-12-20T05:00:00Z'),
                ('a-fallback', 'agy', 'Fallback', 0, 102, '/tmp/r', 'completed', NULL, '2026-12-20T00:00:00Z', '2026-12-20T02:00:00Z'),
                ('a-running', 'omp', 'Runner', 0, 103, '/tmp/r', 'running', 'Busy', '2026-12-20T00:00:00Z', '2026-12-20T03:00:00Z'),
                ('a-archived', 'omp', 'Done', 0, 104, '/tmp/r', 'archived', 'Old', '2026-12-20T00:00:00Z', '2026-12-20T04:00:00Z');
            INSERT INTO attention_queue (
                id, agent_id, agent_name, reason, summary, created_at, updated_at
            ) VALUES
                ('aq-1', 'a-backfill', 'Backfill', 'completed', 'Done', '2026-12-20T01:00:00Z', '2026-12-20T05:00:00Z'),
                ('aq-stale', 'a-running', 'Runner', 'completed', 'Stale', '2026-12-20T00:30:00Z', '2026-12-20T00:30:00Z');
            "#,
        )
        .unwrap();
    }

    // Open twice to confirm migration is idempotent.
    let store = Store::open(&db_path).unwrap();
    drop(store);
    let store = Store::open(&db_path).unwrap();

    // Legacy attention_queue table must be dropped.
    let conn = rusqlite::Connection::open(&db_path).unwrap();
    let table_count: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'attention_queue'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(table_count, 0);

    // Backfilled from attention_queue.created_at when present, else agents.updated_at.
    assert_eq!(
        store.get_agent("a-backfill").unwrap().unwrap().attention_since.as_deref(),
        Some("2026-12-20T01:00:00Z")
    );
    assert_eq!(
        store.get_agent("a-fallback").unwrap().unwrap().attention_since.as_deref(),
        Some("2026-12-20T02:00:00Z")
    );
    assert_eq!(
        store.get_agent("a-running").unwrap().unwrap().attention_since,
        None
    );
    assert_eq!(
        store.get_agent("a-archived").unwrap().unwrap().attention_since,
        None
    );

    // Queue order follows backfilled attention_since (a-backfill at 01:00 before a-fallback at 02:00),
    // excludes Running/Archived, and synthesizes fallback summary for blank last_summary.
    let items = store.list_attention().unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(items[0].agent_id, "a-backfill");
    assert_eq!(items[0].summary, "Done");
    assert_eq!(items[1].agent_id, "a-fallback");
    assert_eq!(items[1].summary, "Fallback completed its turn.");

    // Store::snapshot reads focus, agents, attention, and messages consistently.
    store.set_focus(Some("a-backfill")).unwrap();
    let snap = store.snapshot(10).unwrap();
    assert_eq!(snap.focused_agent_id.as_deref(), Some("a-backfill"));
    assert_eq!(snap.agents.len(), 3);
    assert_eq!(snap.attention.len(), 2);
    assert_eq!(snap.attention[0].agent_id, "a-backfill");
}

#[test]
fn list_attention_final_tie_breaker_matches_cmp_agents_by_attention_priority() {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(dir.path().join("state.db")).unwrap();

    // Insert in reverse lexicographical id order with identical status, attention_since,
    // created_at, and updated_at so only the final tie-breaker distinguishes them.
    let ts = "2026-12-25T01:00:00Z";
    for (id, pid) in [("w-z", 4001), ("w-a", 4002), ("w-m", 4003)] {
        let mut agent = sample_agent(id, AgentCli::Omp, pid, Some(pid as u64));
        agent.status = AgentStatus::Completed;
        agent.attention_since = Some(ts.into());
        agent.created_at = ts.into();
        agent.updated_at = ts.into();
        agent.last_summary = Some(format!("{id} done"));
        store.upsert_agent(&agent).unwrap();
    }

    let mut agents = store.list_agents(false).unwrap();
    agents.sort_by(hypersession_core::cmp_agents_by_attention_priority);
    let comparator_order: Vec<String> = agents.into_iter().map(|a| a.id).collect();
    let store_order: Vec<String> = store
        .list_attention()
        .unwrap()
        .into_iter()
        .map(|i| i.agent_id)
        .collect();

    assert_eq!(comparator_order, vec!["w-a", "w-m", "w-z"]);
    assert_eq!(store_order, comparator_order);
}

#[test]
fn transition_live_agent_updates_live_rows_and_refuses_archived_or_interrupted() {
    let store = Store::open_in_memory().unwrap();

    // Missing row returns false.
    let missing = sample_agent("missing", AgentCli::Agy, 1001, Some(10));
    assert!(!store.transition_live_agent(&missing).unwrap());

    // Live Running -> Interrupted succeeds and populates attention_since.
    let mut live = sample_agent("live-1", AgentCli::Agy, 1002, Some(20));
    live.status = AgentStatus::Running;
    live.updated_at = "2026-12-25T10:00:00Z".into();
    store.upsert_agent(&live).unwrap();

    let mut interrupted = live.clone();
    interrupted.previous_status = Some(AgentStatus::Running);
    interrupted.status = AgentStatus::Interrupted;
    interrupted.updated_at = "2026-12-25T10:01:00Z".into();
    assert!(store.transition_live_agent(&interrupted).unwrap());

    let persisted = store.get_agent("live-1").unwrap().unwrap();
    assert_eq!(persisted.status, AgentStatus::Interrupted);
    assert_eq!(persisted.previous_status, Some(AgentStatus::Running));
    assert_eq!(
        persisted.attention_since.as_deref(),
        Some("2026-12-25T10:01:00Z")
    );

    // Already Interrupted row cannot be overwritten by transition_live_agent.
    let mut retry = interrupted.clone();
    retry.status = AgentStatus::Completed;
    retry.updated_at = "2026-12-25T10:02:00Z".into();
    assert!(!store.transition_live_agent(&retry).unwrap());
    assert_eq!(
        store.get_agent("live-1").unwrap().unwrap().status,
        AgentStatus::Interrupted
    );

    // Archived row cannot be overwritten back to Interrupted.
    let mut arch = sample_agent("arch-1", AgentCli::Agy, 1003, Some(30));
    arch.status = AgentStatus::Archived;
    arch.updated_at = "2026-12-25T10:03:00Z".into();
    store.upsert_agent(&arch).unwrap();

    let mut stale_int = arch.clone();
    stale_int.status = AgentStatus::Interrupted;
    stale_int.previous_status = Some(AgentStatus::Running);
    stale_int.updated_at = "2026-12-25T10:04:00Z".into();
    assert!(!store.transition_live_agent(&stale_int).unwrap());

    let persisted_arch = store.get_agent("arch-1").unwrap().unwrap();
    assert_eq!(persisted_arch.status, AgentStatus::Archived);
    assert_eq!(persisted_arch.previous_status, None);
    assert_eq!(persisted_arch.attention_since, None);
}

#[test]
fn agent_status_is_live_excludes_archived_and_interrupted() {
    assert!(AgentStatus::Idle.is_live());
    assert!(AgentStatus::Running.is_live());
    assert!(AgentStatus::NeedsInput.is_live());
    assert!(AgentStatus::Completed.is_live());
    assert!(AgentStatus::Failed.is_live());
    assert!(!AgentStatus::Interrupted.is_live());
    assert!(!AgentStatus::Archived.is_live());
}

#[test]
fn reattach_interrupted_agent_only_updates_interrupted_rows() {
    let store = Store::open_in_memory().unwrap();

    // Missing row returns false.
    let missing = sample_agent("missing", AgentCli::Agy, 2001, Some(10));
    assert!(!store.reattach_interrupted_agent(&missing).unwrap());

    // Interrupted -> Running succeeds and clears attention_since.
    let mut interrupted = sample_agent("int-1", AgentCli::Agy, 2002, Some(20));
    interrupted.status = AgentStatus::Interrupted;
    interrupted.previous_status = Some(AgentStatus::Running);
    interrupted.attention_since = Some("2026-12-25T10:00:00Z".into());
    interrupted.updated_at = "2026-12-25T10:00:00Z".into();
    store.upsert_agent(&interrupted).unwrap();

    let mut reattached = interrupted.clone();
    reattached.status = AgentStatus::Running;
    reattached.previous_status = None;
    reattached.updated_at = "2026-12-25T10:05:00Z".into();
    assert!(store.reattach_interrupted_agent(&reattached).unwrap());

    let persisted = store.get_agent("int-1").unwrap().unwrap();
    assert_eq!(persisted.status, AgentStatus::Running);
    assert_eq!(persisted.previous_status, None);
    assert_eq!(persisted.attention_since, None);
    assert_eq!(persisted.updated_at, "2026-12-25T10:05:00Z");

    // Already-live row returns false without mutating it.
    let mut second_attempt = reattached.clone();
    second_attempt.status = AgentStatus::Idle;
    second_attempt.last_summary = Some("Should not overwrite".into());
    second_attempt.updated_at = "2026-12-25T10:06:00Z".into();
    assert!(!store.reattach_interrupted_agent(&second_attempt).unwrap());

    let still_live = store.get_agent("int-1").unwrap().unwrap();
    assert_eq!(still_live.status, AgentStatus::Running);
    assert_eq!(still_live.last_summary, reattached.last_summary);
    assert_eq!(still_live.updated_at, "2026-12-25T10:05:00Z");

    // Archived row returns false without mutating it.
    let mut archived = sample_agent("arch-1", AgentCli::Agy, 2003, Some(30));
    archived.status = AgentStatus::Archived;
    archived.updated_at = "2026-12-25T10:07:00Z".into();
    store.upsert_agent(&archived).unwrap();

    let mut revive = archived.clone();
    revive.status = AgentStatus::Running;
    revive.last_summary = Some("Should not revive".into());
    revive.updated_at = "2026-12-25T10:08:00Z".into();
    assert!(!store.reattach_interrupted_agent(&revive).unwrap());

    let still_archived = store.get_agent("arch-1").unwrap().unwrap();
    assert_eq!(still_archived.status, AgentStatus::Archived);
    assert_eq!(still_archived.last_summary, archived.last_summary);
    assert_eq!(still_archived.updated_at, "2026-12-25T10:07:00Z");
}

#[test]
fn ledger_migrates_generation_and_discards_stale_summary_by_generation() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("gen_migration.db");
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
                previous_status TEXT,
                attention_since TEXT,
                last_summary TEXT,
                needs_from_user TEXT,
                pending_question_json TEXT,
                last_turn_source TEXT,
                last_cursor TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            INSERT INTO agents (
                id, cli, name, adopted, pid, repo_path, status, last_summary, created_at, updated_at
            ) VALUES (
                'mig-1', 'agy', 'Migrated', 0, 1001, '/tmp/repo', 'idle', 'Initial',
                '2026-12-25T00:00:00Z', '2026-12-25T00:00:00Z'
            );
            "#,
        )
        .unwrap();
    }

    // Open twice to verify idempotent migration defaults generation to 0.
    let store = Store::open(&db_path).unwrap();
    drop(store);
    let store = Store::open(&db_path).unwrap();
    assert_eq!(store.agent_generation("mig-1").unwrap(), Some(0));

    // Turn completed bumps generation to 1.
    let (gen1, src1) = store
        .record_turn_completed("mig-1", AgentStatus::Completed, Some("sess-1"), "2026-12-25T00:01:00Z")
        .unwrap()
        .expect("turn completed should succeed");
    assert_eq!(gen1, 1);
    assert_eq!(src1, TurnSource::Keyboard);

    // A newer turn starts before the async summary returns -> bumps generation to 2.
    let gen2 = store
        .record_turn_started("mig-1", Some(TurnSource::Voice), "2026-12-25T00:02:00Z")
        .unwrap()
        .expect("turn started should succeed");
    assert_eq!(gen2, 2);

    // Stale summary from gen1 is rejected atomically.
    let stale = store
        .apply_agent_summary(
            "mig-1",
            gen1,
            Some(AgentStatus::Completed),
            "Stale summary",
            None,
            "2026-12-25T00:02:01Z",
        )
        .unwrap();
    assert!(stale.is_none());
    let still_running = store.get_agent("mig-1").unwrap().unwrap();
    assert_eq!(still_running.status, AgentStatus::Running);
    assert_eq!(still_running.last_summary.as_deref(), Some("Initial"));

    // Matching generation applies cleanly when status is eligible.
    let q = PendingQuestion {
        request_id: "q1".into(),
        question: "Proceed?".into(),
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
        created_at: "2026-12-25T00:03:00Z".into(),
    };
    let gen3 = store
        .record_needs_input("mig-1", &q, "2026-12-25T00:03:00Z")
        .unwrap()
        .expect("needs input should succeed");
    assert_eq!(gen3, 3);
    let applied = store
        .apply_agent_summary(
            "mig-1",
            gen3,
            None,
            "Waiting for confirmation",
            Some("Say yes"),
            "2026-12-25T00:03:05Z",
        )
        .unwrap()
        .expect("matching generation summary should apply");
    assert_eq!(applied.status, AgentStatus::NeedsInput);
    assert_eq!(applied.last_summary.as_deref(), Some("Waiting for confirmation"));
    assert_eq!(applied.needs_from_user.as_deref(), Some("Say yes"));
}

#[test]
fn ledger_archives_with_siblings_and_guards_handle_matches_against_races() {
    use hypersession_core::LiveHandle;

    let store = Store::open_in_memory().unwrap();

    let mut primary = sample_agent("p1", AgentCli::Agy, 3001, Some(100));
    primary.kitty_socket = Some("unix:/tmp/k".into());
    primary.kitty_window_id = Some(42);
    primary.status = AgentStatus::Running;

    let mut sibling = sample_agent("s1", AgentCli::Agy, 3002, Some(200));
    sibling.kitty_socket = Some("unix:/tmp/k".into());
    sibling.kitty_window_id = Some(42);
    sibling.status = AgentStatus::Idle;

    let mut unrelated = sample_agent("u1", AgentCli::Agy, 3003, Some(300));
    unrelated.kitty_socket = Some("unix:/tmp/k".into());
    unrelated.kitty_window_id = Some(99);
    unrelated.status = AgentStatus::Running;

    store.upsert_agent(&primary).unwrap();
    store.upsert_agent(&sibling).unwrap();
    store.upsert_agent(&unrelated).unwrap();
    store.set_focus(Some("s1")).unwrap();

    let stale_primary_handle = LiveHandle::from_agent(&primary);
    let outcome = store
        .archive_agent_with_siblings("p1", "2026-12-25T11:00:00Z")
        .unwrap()
        .expect("archive should succeed");
    assert!(!outcome.already_archived);
    assert_eq!(outcome.agent.status, AgentStatus::Archived);
    assert_eq!(outcome.archived_sibling_ids, vec!["s1".to_string()]);
    assert_eq!(
        store.get_agent("s1").unwrap().unwrap().status,
        AgentStatus::Archived
    );
    assert_eq!(
        store.get_agent("u1").unwrap().unwrap().status,
        AgentStatus::Running
    );
    // Focus pointed to the archived sibling, so it must be cleared atomically.
    assert_eq!(store.get_focus().unwrap(), None);

    // Repeating archive returns already_archived = true.
    let repeat = store
        .archive_agent_with_siblings("p1", "2026-12-25T11:00:05Z")
        .unwrap()
        .unwrap();
    assert!(repeat.already_archived);

    // Stale reconcile dead verdict after archive must be ignored.
    assert!(
        !store
            .mark_interrupted_if_handle_matches("p1", &stale_primary_handle, "2026-12-25T11:01:00Z")
            .unwrap()
    );
    assert_eq!(
        store.get_agent("p1").unwrap().unwrap().status,
        AgentStatus::Archived
    );

    // Handle mismatch on live agent skips both archive and interrupt.
    let wrong_handle = LiveHandle {
        pid: 3003,
        proc_start_time: Some(999),
        kitty_window_id: Some(99),
    };
    assert!(
        !store
            .archive_agent_if_handle_matches("u1", &wrong_handle, "2026-12-25T11:02:00Z")
            .unwrap()
    );
    assert!(
        !store
            .mark_interrupted_if_handle_matches("u1", &wrong_handle, "2026-12-25T11:02:00Z")
            .unwrap()
    );
    assert_eq!(
        store.get_agent("u1").unwrap().unwrap().status,
        AgentStatus::Running
    );
}

#[test]
fn ledger_preserves_turn_source_across_pid_promotion_and_restores_interrupted() {
    use hypersession_core::{LiveHandle, RestoreHandle};

    let store = Store::open_in_memory().unwrap();
    let mut agent = sample_agent("promo-1", AgentCli::Agy, 4001, Some(10));
    agent.status = AgentStatus::Running;
    agent.last_turn_source = None;
    store.upsert_agent(&agent).unwrap();

    assert!(
        store
            .record_turn_source_for_process(AgentCli::Agy, 4001, TurnSource::Voice, "2026-12-25T12:00:00Z")
            .unwrap()
    );

    // Promote PID via transition_live_agent without touching last_turn_source.
    let mut promoted = store.get_agent("promo-1").unwrap().unwrap();
    promoted.pid = 4099;
    promoted.proc_start_time = Some(99);
    promoted.updated_at = "2026-12-25T12:01:00Z".into();
    assert!(store.transition_live_agent(&promoted).unwrap());

    // TurnCompleted sees the persisted Voice source with no in-memory PID rekeying.
    let (_gen, source) = store
        .record_turn_completed("promo-1", AgentStatus::Completed, None, "2026-12-25T12:02:00Z")
        .unwrap()
        .expect("turn completed should succeed");
    assert_eq!(source, TurnSource::Voice);

    // Mark interrupted conditionally on matching live handle.
    let live_now = store.get_agent("promo-1").unwrap().unwrap();
    let handle = LiveHandle::from_agent(&live_now);
    assert!(
        store
            .mark_interrupted_if_handle_matches("promo-1", &handle, "2026-12-25T12:03:00Z")
            .unwrap()
    );
    let interrupted = store.get_agent("promo-1").unwrap().unwrap();
    assert_eq!(interrupted.status, AgentStatus::Interrupted);
    assert_eq!(interrupted.previous_status, Some(AgentStatus::Completed));
    assert_eq!(interrupted.kitty_socket, None);
    assert_eq!(interrupted.kitty_window_id, None);
    assert_eq!(interrupted.proc_start_time, None);

    // Restore interrupted agent atomically with a new handle.
    let restore_handle = RestoreHandle {
        pid: 4200,
        proc_start_time: Some(500),
        kitty_socket: Some("unix:/tmp/k2".into()),
        kitty_window_id: Some(77),
        session_id: Some("sess-restored".into()),
        transcript_path: Some(PathBuf::from("/tmp/restored.jsonl")),
    };
    let restored = store
        .restore_interrupted_agent("promo-1", &restore_handle, AgentStatus::Idle, "2026-12-25T12:04:00Z")
        .unwrap()
        .expect("restore should succeed");
    assert_eq!(restored.status, AgentStatus::Idle);
    assert_eq!(restored.previous_status, None);
    assert_eq!(restored.pid, 4200);
    assert_eq!(restored.proc_start_time, Some(500));
    assert_eq!(restored.kitty_window_id, Some(77));
    assert_eq!(restored.session_id.as_deref(), Some("sess-restored"));

    // Second restore on now-live row must return None.
    assert!(
        store
            .restore_interrupted_agent("promo-1", &restore_handle, AgentStatus::Running, "2026-12-25T12:05:00Z")
            .unwrap()
            .is_none()
    );
}

#[test]
fn resolve_agent_enforces_unified_precedence_and_error_modes() {
    use hypersession_core::ResolveMode;

    let store = Store::open_in_memory().unwrap();

    let mut live_a = sample_agent("id-alpha", AgentCli::Agy, 5001, Some(1));
    live_a.name = "Alpha".into();
    live_a.status = AgentStatus::Running;

    let mut live_b = sample_agent("id-alpine", AgentCli::Agy, 5002, Some(2));
    live_b.name = "Alpine".into();
    live_b.status = AgentStatus::Idle;

    let mut interrupted = sample_agent("id-old-alpha", AgentCli::Agy, 5003, Some(3));
    interrupted.name = "Alpha".into();
    interrupted.status = AgentStatus::Interrupted;

    let mut archived = sample_agent("id-arch", AgentCli::Agy, 5004, Some(4));
    archived.name = "Ghost".into();
    archived.status = AgentStatus::Archived;

    store.upsert_agent(&live_a).unwrap();
    store.upsert_agent(&live_b).unwrap();
    store.upsert_agent(&interrupted).unwrap();
    store.upsert_agent(&archived).unwrap();

    // None resolves focus.
    assert!(matches!(
        store.resolve_agent(None, ResolveMode::Default),
        Err(StoreError::AgentNotFound(label)) if label == "<focused>"
    ));
    store.set_focus(Some("id-alpine")).unwrap();
    assert_eq!(
        store.resolve_agent(None, ResolveMode::Default).unwrap().id,
        "id-alpine"
    );

    // Blank explicit query fails with EmptyAgentIdentifier.
    assert!(matches!(
        store.resolve_agent(Some("   "), ResolveMode::Default),
        Err(StoreError::EmptyAgentIdentifier)
    ));

    // Exact ID always wins.
    assert_eq!(
        store
            .resolve_agent(Some("id-arch"), ResolveMode::LiveOnly)
            .unwrap()
            .id,
        "id-arch"
    );

    // Exact live name match wins in Default, Interrupted exact name wins in PreferInterrupted.
    assert_eq!(
        store
            .resolve_agent(Some("alpha"), ResolveMode::Default)
            .unwrap()
            .id,
        "id-alpha"
    );
    assert_eq!(
        store
            .resolve_agent(Some("alpha"), ResolveMode::PreferInterrupted)
            .unwrap()
            .id,
        "id-old-alpha"
    );

    // Unique substring works; ambiguous substring returns AmbiguousAgent.
    assert_eq!(
        store
            .resolve_agent(Some("pin"), ResolveMode::Default)
            .unwrap()
            .id,
        "id-alpine"
    );
    assert!(matches!(
        store.resolve_agent(Some("alp"), ResolveMode::Default),
        Err(StoreError::AmbiguousAgent { .. })
    ));

    // Archived exact name falls back in Default, excluded in LiveOnly.
    assert_eq!(
        store
            .resolve_agent(Some("ghost"), ResolveMode::Default)
            .unwrap()
            .id,
        "id-arch"
    );
    assert!(matches!(
        store.resolve_agent(Some("ghost"), ResolveMode::LiveOnly),
        Err(StoreError::AgentNotFound(name)) if name == "ghost"
    ));
}

#[test]
fn effort_persists_and_migrates_idempotently() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("legacy.db");

    // Create a legacy DB without the `effort` column.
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
                previous_status TEXT,
                attention_since TEXT,
                last_summary TEXT,
                needs_from_user TEXT,
                pending_question_json TEXT,
                last_turn_source TEXT,
                last_cursor TEXT,
                generation INTEGER NOT NULL DEFAULT 0,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            "#,
        )
        .unwrap();
    }

    let store = Store::open(&db_path).unwrap();
    let mut agent = sample_agent("a-eff", AgentCli::Agy, 4242, Some(100));
    agent.model = Some("Orchestrator (Neon/Helium)".into());
    agent.effort = Some("planner=medium, executor=medium".into());
    store.upsert_agent(&agent).unwrap();

    let loaded = store.get_agent("a-eff").unwrap().unwrap();
    assert_eq!(loaded.effort.as_deref(), Some("planner=medium, executor=medium"));

    // Updating only effort preserves model.
    let updated = store
        .update_agent_model_and_effort(
            "a-eff",
            None,
            Some("planner=high, executor=medium"),
            false,
            "2026-12-25T12:00:00Z",
        )
        .unwrap()
        .unwrap();
    assert_eq!(updated.model.as_deref(), Some("Orchestrator (Neon/Helium)"));
    assert_eq!(updated.effort.as_deref(), Some("planner=high, executor=medium"));

    // Updating model with clear_effort = true and effort = None clears effort to NULL.
    let cleared = store
        .update_agent_model_and_effort(
            "a-eff",
            Some("Gemini Neon"),
            None,
            true,
            "2026-12-25T12:01:00Z",
        )
        .unwrap()
        .unwrap();
    assert_eq!(cleared.model.as_deref(), Some("Gemini Neon"));
    assert_eq!(cleared.effort, None);

    // Re-opening is idempotent.
    let reopened = Store::open(&db_path).unwrap();
    assert_eq!(
        reopened.get_agent("a-eff").unwrap().unwrap().model.as_deref(),
        Some("Gemini Neon")
    );
}

#[test]
fn manual_question_sync_and_summary_update_store_correctly() {
    use hypersession_core::{PendingQuestion, QuestionItem, QuestionOption};

    let store = Store::open_in_memory().unwrap();
    let mut agent = sample_agent("mq-agent", AgentCli::Agy, 4242, None);
    agent.status = AgentStatus::Running;
    agent.last_turn_source = Some(TurnSource::Keyboard);
    agent.last_summary = Some("Initial summary".into());
    store.upsert_agent(&agent).unwrap();

    let mut pq = PendingQuestion {
        request_id: "req-mq".into(),
        question: "Which DB?".into(),
        options: vec![
            QuestionOption {
                id: "1".into(),
                label: "Postgres".into(),
                description: None,
                selected: false,
            },
            QuestionOption {
                id: "2".into(),
                label: "SQLite".into(),
                description: None,
                selected: false,
            },
        ],
        multi_select: false,
        questions: vec![
            QuestionItem {
                id: None,
                header: None,
                question: "Which DB?".into(),
                options: vec![
                    QuestionOption {
                        id: "1".into(),
                        label: "Postgres".into(),
                        description: None,
                        selected: false,
                    },
                    QuestionOption {
                        id: "2".into(),
                        label: "SQLite".into(),
                        description: None,
                        selected: false,
                    },
                ],
                multi_select: false,
                recommended: None,
            },
            QuestionItem {
                id: None,
                header: None,
                question: "Enable cache?".into(),
                options: vec![
                    QuestionOption {
                        id: "1".into(),
                        label: "Yes".into(),
                        description: None,
                        selected: false,
                    },
                    QuestionOption {
                        id: "2".into(),
                        label: "No".into(),
                        description: None,
                        selected: false,
                    },
                ],
                multi_select: false,
                recommended: None,
            },
        ],
        current_index: 0,
        answered: Vec::new(),
        raw_html: None,
        created_at: "2026-12-25T10:00:00Z".into(),
    };

    // sync_to_index forward
    assert!(pq.sync_to_index(1));
    assert_eq!(pq.current_index, 1);
    assert_eq!(pq.question, "Enable cache?");
    assert_eq!(pq.answered, vec!["(answered manually)"]);
    assert!(!pq.sync_to_index(1));

    // sync_to_index backward
    assert!(pq.sync_to_index(0));
    assert_eq!(pq.current_index, 0);
    assert_eq!(pq.question, "Which DB?");
    assert!(pq.answered.is_empty());

    // Enter NeedsInput and sync manual progress (must preserve last_turn_source = Keyboard)
    store
        .record_needs_input("mq-agent", &pq, "2026-12-25T10:00:01Z")
        .unwrap();
    let attention_before = store.get_agent("mq-agent").unwrap().unwrap().attention_since;
    pq.sync_to_index(1);
    let synced = store
        .sync_manual_question_progress(
            "mq-agent",
            &pq,
            Some("Question 2/2: Enable cache?"),
            "2026-12-25T10:00:02Z",
        )
        .unwrap()
        .unwrap();
    assert_eq!(synced.status, AgentStatus::NeedsInput);
    assert_eq!(synced.last_turn_source, Some(TurnSource::Keyboard));
    assert_eq!(synced.attention_since, attention_before);
    assert_eq!(synced.pending_question.unwrap().current_index, 1);
    assert_eq!(
        synced.needs_from_user.as_deref(),
        Some("Question 2/2: Enable cache?")
    );

    // Final manual answer with summary clears pending question and sets Running + last_summary.
    let generation = store
        .record_question_answered_with_summary(
            "mq-agent",
            Some("User answered manually (A1: Postgres); Agent resumed."),
            "2026-12-25T10:00:05Z",
        )
        .unwrap();
    assert!(generation.is_some());
    let done = store.get_agent("mq-agent").unwrap().unwrap();
    assert_eq!(done.status, AgentStatus::Running);
    assert!(done.pending_question.is_none());
    assert!(done.needs_from_user.is_none());
    assert_eq!(
        done.last_summary.as_deref(),
        Some("User answered manually (A1: Postgres); Agent resumed.")
    );
}
