use std::collections::HashMap;
use std::path::PathBuf;

use hypersession_core::{
    AppConfig, CtlRequest, CtlResponse, DaemonStatus, DispatchMode, PendingQuestion,
    QuestionOption, SummarizerState, TurnSource, VoiceProvider, VoiceState, AgentCli, AgentEvent,
    default_db_path,
};

#[test]
fn ctl_request_and_response_round_trip_as_snake_case_json() {
    let req = CtlRequest::SwitchProvider {
        provider: Some(VoiceProvider::Openai),
    };
    let json = serde_json::to_string(&req).unwrap();
    assert_eq!(json, r#"{"type":"switch_provider","provider":"openai"}"#);
    assert_eq!(
        serde_json::from_str::<CtlRequest>(&json).unwrap(),
        req
    );

    let focus_req = CtlRequest::FocusTui;
    let focus_json = serde_json::to_string(&focus_req).unwrap();
    assert_eq!(focus_json, r#"{"type":"focus_tui"}"#);
    assert_eq!(
        serde_json::from_str::<CtlRequest>(&focus_json).unwrap(),
        focus_req
    );

    let event_req = CtlRequest::AgentEvent {
        event: AgentEvent::NeedsInput {
            cli: AgentCli::Agy,
            pid: 4242,
            question: PendingQuestion {
                request_id: "req-1".into(),
                question: "Pick a target?".into(),
                options: vec![QuestionOption {
                    id: "opt-1".into(),
                    label: "Staging".into(),
                    description: Some("Safe env".into()),
                    selected: false,
                }],
                multi_select: false,
                questions: Vec::new(),
                current_index: 0,
                answered: Vec::new(),
                raw_html: None,
                created_at: "2026-12-24T00:00:00Z".into(),
            },
        },
    };
    let event_json = serde_json::to_string(&event_req).unwrap();
    assert_eq!(
        serde_json::from_str::<CtlRequest>(&event_json).unwrap(),
        event_req
    );

    let resp = CtlResponse::Ok {
        message: Some("switched".into()),
        status: Some(DaemonStatus {
            pid: 123,
            socket_path: PathBuf::from("/tmp/hs.sock"),
            voice_state: VoiceState::Standby,
            voice_enabled: true,
            provider: VoiceProvider::Openai,
            muted: true,
            ptt_active: false,
            aec_enabled: true,
            summarizer_state: SummarizerState::Up,
            focused_agent_id: Some("w-1".into()),
            agent_count: 2,
            attention_count: 1,
            context_usage: None,
        }),
        stopped_agents: None,
        restored_agents: None,
        failed_restores: None,
    };
    let resp_json = serde_json::to_string(&resp).unwrap();
    assert_eq!(
        serde_json::from_str::<CtlResponse>(&resp_json).unwrap(),
        resp
    );

    // Ensure enums serialize in expected snake_case form.
    assert_eq!(
        serde_json::to_string(&DispatchMode::Queue).unwrap(),
        "\"queue\""
    );
    assert_eq!(
        serde_json::to_string(&TurnSource::Keyboard).unwrap(),
        "\"keyboard\""
    );
    for (state, expected) in [
        (SummarizerState::Up, "\"up\""),
        (SummarizerState::Working, "\"working\""),
        (SummarizerState::Down, "\"down\""),
        (SummarizerState::Error, "\"error\""),
    ] {
        let json = serde_json::to_string(&state).unwrap();
        assert_eq!(json, expected);
        assert_eq!(serde_json::from_str::<SummarizerState>(&json).unwrap(), state);
    }

    // Legacy DaemonStatus payloads omitting summarizer_state default to Down.
    let legacy_status_json = r#"{
        "pid": 123,
        "socket_path": "/tmp/hs.sock",
        "voice_state": "standby",
        "voice_enabled": true,
        "provider": "openai",
        "muted": false,
        "ptt_active": false,
        "aec_enabled": true,
        "focused_agent_id": null,
        "agent_count": 0,
        "attention_count": 0
    }"#;
    let legacy_status: DaemonStatus = serde_json::from_str(legacy_status_json).unwrap();
    assert_eq!(legacy_status.summarizer_state, SummarizerState::Down);
}

#[test]
fn config_uses_defaults_and_socket_xdg_fallback() {
    let env: HashMap<String, String> = HashMap::new();
    let cfg = AppConfig::from_map(&env).unwrap();

    assert_eq!(cfg.db_path, default_db_path(None, None));
    assert_eq!(cfg.voice_provider, VoiceProvider::Elevenlabs);
    assert!((cfg.voice_speed - 1.15).abs() < f32::EPSILON);
    assert_eq!(cfg.voice_idle_sleep_ms, 15_000);
    assert_eq!(cfg.elevenlabs_realtime_model, "eleven_realtime_v1_max");
    assert_eq!(cfg.elevenlabs_realtime_voice, "brian");
    assert_eq!(cfg.elevenlabs_turn_eagerness, "low");
    assert_eq!(cfg.elevenlabs_api_base_url, "https://api.elevenlabs.io");
    assert_eq!(cfg.openai_realtime_model, "gpt-realtime");
    assert_eq!(cfg.openai_realtime_voice, "marin");
    assert_eq!(
        cfg.summarizer_api_url,
        "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions"
    );
    assert_eq!(cfg.summarizer_model, "gemini-3.5-flash-lite");
    assert_eq!(cfg.default_agent_cli, AgentCli::Omp);
    assert_eq!(cfg.default_agent_model, None);
    assert_eq!(cfg.tui_focus_shortcut, "super+section");
    assert_eq!(cfg.gemini_thinking_level.as_deref(), Some("low"));
    assert_eq!(cfg.gemini_vad_silence_duration_ms, 1_000);
    assert_eq!(cfg.gemini_compression_trigger_tokens, 24_000);
    assert_eq!(cfg.gemini_compression_target_tokens, 12_000);

    let expected_fallback = PathBuf::from(format!(
        "/tmp/hypersession-{}.sock",
        unsafe { libc::geteuid() }
    ));
    assert_eq!(cfg.socket_path, expected_fallback);
}

#[test]
fn default_db_path_uses_xdg_state_home_or_local_state_fallback() {
    assert_eq!(
        default_db_path(Some("/xdg/state"), Some("/home/alice")),
        PathBuf::from("/xdg/state/hypersession/hypersession.db")
    );
    assert_eq!(
        default_db_path(Some(""), Some("/home/alice")),
        PathBuf::from("/home/alice/.local/state/hypersession/hypersession.db")
    );
    assert_eq!(
        default_db_path(None, Some("/home/alice")),
        PathBuf::from("/home/alice/.local/state/hypersession/hypersession.db")
    );

    let mut env = HashMap::new();
    env.insert("XDG_STATE_HOME".into(), "/custom/state".into());
    env.insert("DEFAULT_AGENT_CLI".into(), "agy".into());
    env.insert("DEFAULT_AGENT_MODEL".into(), "gemini-4-neon-high".into());
    let cfg = AppConfig::from_map(&env).unwrap();
    assert_eq!(
        cfg.db_path,
        PathBuf::from("/custom/state/hypersession/hypersession.db")
    );
    assert_eq!(cfg.default_agent_cli, AgentCli::Agy);
    assert_eq!(
        cfg.default_agent_model.as_deref(),
        Some("gemini-4-neon-high")
    );
}

#[test]
fn config_prefers_xdg_runtime_dir_and_explicit_overrides_and_clamps_speed() {
    let mut env = HashMap::new();
    env.insert("XDG_RUNTIME_DIR".into(), "/run/user/1000".into());
    env.insert("VOICE_PROVIDER".into(), "openai".into());
    env.insert("VOICE_SPEED".into(), "9.5".into());
    env.insert("VOICE_IDLE_SLEEP_MS".into(), "0".into());
    env.insert("OPENAI_API_KEY".into(), "sk-test".into());
    env.insert("PROJECT_ROOTS".into(), "/tmp/a, /tmp/b".into());
    env.insert("OPENAI_SUMMARIZER_MODEL".into(), "gpt-4o-mini".into());

    let cfg = AppConfig::from_map(&env).unwrap();
    assert_eq!(
        cfg.socket_path,
        PathBuf::from("/run/user/1000/hypersession.sock")
    );
    assert_eq!(cfg.voice_provider, VoiceProvider::Openai);
    assert!((cfg.voice_speed - 1.5).abs() < f32::EPSILON);
    assert_eq!(cfg.voice_idle_sleep_ms, 0);
    assert_eq!(
        cfg.summarizer_api_url,
        "https://api.openai.com/v1/chat/completions"
    );
    assert_eq!(cfg.summarizer_api_key.as_deref(), Some("sk-test"));
    assert_eq!(cfg.summarizer_model, "gpt-4o-mini");
    assert_eq!(
        cfg.project_roots,
        vec![PathBuf::from("/tmp/a"), PathBuf::from("/tmp/b")]
    );

    env.insert(
        "HYPERSESSION_SOCKET".into(),
        "/tmp/custom-hypersession.sock".into(),
    );
    env.insert("VOICE_SPEED".into(), "0.1".into());
    let cfg2 = AppConfig::from_map(&env).unwrap();
    assert_eq!(
        cfg2.socket_path,
        PathBuf::from("/tmp/custom-hypersession.sock")
    );
    assert!((cfg2.voice_speed - 0.25).abs() < f32::EPSILON);
}

#[test]
fn config_loads_dotenv_file_without_overriding_existing_env() {
    let dir = tempfile::tempdir().unwrap();
    let dotenv = dir.path().join(".env");
    std::fs::write(
        &dotenv,
        "DB_PATH=/tmp/from-dotenv.db\nVOICE_PROVIDER=openai\nVOICE_SPEED=1.25\nELEVENLABS_LANGUAGE=fr\n",
    )
    .unwrap();

    let mut existing = HashMap::new();
    existing.insert("VOICE_PROVIDER".into(), "elevenlabs".into());

    let cfg = AppConfig::load_from_dotenv_with_overrides(&dotenv, &existing).unwrap();
    assert_eq!(cfg.db_path, PathBuf::from("/tmp/from-dotenv.db"));
    assert_eq!(cfg.voice_provider, VoiceProvider::Elevenlabs);
    assert!((cfg.voice_speed - 1.25).abs() < f32::EPSILON);
    assert_eq!(cfg.elevenlabs_language.as_deref(), Some("fr"));
}

#[test]
fn config_falls_back_to_provider_with_api_key() {
    let mut env = HashMap::new();
    env.insert("OPENAI_API_KEY".into(), "sk-only".into());
    let cfg = AppConfig::from_map(&env).unwrap();
    assert_eq!(cfg.voice_provider, VoiceProvider::Openai);

    let mut gemini_env = HashMap::new();
    gemini_env.insert("GEMINI_API_KEY".into(), "gm-only".into());
    let gemini_cfg = AppConfig::from_map(&gemini_env).unwrap();
    assert_eq!(gemini_cfg.voice_provider, VoiceProvider::Gemini);
    assert_eq!(gemini_cfg.gemini_live_model, "gemini-live-1");
    assert_eq!(gemini_cfg.gemini_live_voice, "Kore");
    assert_eq!(
        gemini_cfg.gemini_api_base_url,
        "https://generativelanguage.googleapis.com"
    );

    let mut google_env = HashMap::new();
    google_env.insert("GOOGLE_API_KEY".into(), "g-fallback".into());
    google_env.insert("VOICE_PROVIDER".into(), "gemini".into());
    google_env.insert("GEMINI_LANGUAGE".into(), "fr-FR".into());
    google_env.insert("GEMINI_THINKING_LEVEL".into(), "low".into());
    google_env.insert(
        "GEMINI_CUSTOM_VOCABULARY".into(),
        " Kubernetes , PostgreSQL, , Kubernetes , FastAPI ".into(),
    );
    let google_cfg = AppConfig::from_map(&google_env).unwrap();
    assert_eq!(google_cfg.voice_provider, VoiceProvider::Gemini);
    assert_eq!(google_cfg.gemini_api_key.as_deref(), Some("g-fallback"));
    assert_eq!(google_cfg.gemini_language.as_deref(), Some("fr-FR"));
    assert_eq!(google_cfg.gemini_thinking_level.as_deref(), Some("low"));
    assert_eq!(
        google_cfg.gemini_custom_vocabulary,
        vec!["Kubernetes", "PostgreSQL", "FastAPI"]
    );

    // Explicit empty GEMINI_THINKING_LEVEL clears the default "low" to None.
    let mut cleared_env = HashMap::new();
    cleared_env.insert("GEMINI_THINKING_LEVEL".into(), "".into());
    cleared_env.insert("GEMINI_COMPRESSION_TRIGGER_TOKENS".into(), "0".into());
    cleared_env.insert("GEMINI_COMPRESSION_TARGET_TOKENS".into(), "4000".into());
    let cleared_cfg = AppConfig::from_map(&cleared_env).unwrap();
    assert_eq!(cleared_cfg.gemini_thinking_level, None);
    assert_eq!(cleared_cfg.gemini_compression_trigger_tokens, 0);
    assert_eq!(cleared_cfg.gemini_compression_target_tokens, 4_000);

    // Invalid compression numbers fail cleanly.
    let mut bad_env = HashMap::new();
    bad_env.insert("GEMINI_COMPRESSION_TRIGGER_TOKENS".into(), "nope".into());
    assert!(AppConfig::from_map(&bad_env).is_err());

    // GEMINI_VAD_SILENCE_DURATION_MS parses, clamps, and rejects invalid numbers.
    let mut vad_env = HashMap::new();
    vad_env.insert("GEMINI_VAD_SILENCE_DURATION_MS".into(), "750".into());
    assert_eq!(
        AppConfig::from_map(&vad_env)
            .unwrap()
            .gemini_vad_silence_duration_ms,
        750
    );
    let mut vad_low = HashMap::new();
    vad_low.insert("GEMINI_VAD_SILENCE_DURATION_MS".into(), "10".into());
    assert_eq!(
        AppConfig::from_map(&vad_low)
            .unwrap()
            .gemini_vad_silence_duration_ms,
        100
    );
    let mut vad_high = HashMap::new();
    vad_high.insert("GEMINI_VAD_SILENCE_DURATION_MS".into(), "50000".into());
    assert_eq!(
        AppConfig::from_map(&vad_high)
            .unwrap()
            .gemini_vad_silence_duration_ms,
        10_000
    );
    let mut vad_bad = HashMap::new();
    vad_bad.insert("GEMINI_VAD_SILENCE_DURATION_MS".into(), "nope".into());
    assert!(AppConfig::from_map(&vad_bad).is_err());

    assert_eq!(VoiceProvider::Elevenlabs.other(), VoiceProvider::Openai);
    assert_eq!(VoiceProvider::Openai.other(), VoiceProvider::Gemini);
    assert_eq!(VoiceProvider::Gemini.other(), VoiceProvider::Elevenlabs);
}

#[test]
fn summarizer_config_pairs_keys_and_endpoints_safely_in_env_and_sqlite() {
    use hypersession_core::config::{
        DEFAULT_SUMMARIZER_API_URL, DEFAULT_SUMMARIZER_MODEL, OPENAI_FALLBACK_SUMMARIZER_API_URL,
        OPENAI_FALLBACK_SUMMARIZER_MODEL,
    };

    assert_eq!(
        DEFAULT_SUMMARIZER_API_URL,
        "https://generativelanguage.googleapis.com/v1beta/openai/chat/completions"
    );
    assert_eq!(DEFAULT_SUMMARIZER_MODEL, "gemini-3.5-flash-lite");
    assert_eq!(
        OPENAI_FALLBACK_SUMMARIZER_API_URL,
        "https://api.openai.com/v1/chat/completions"
    );
    assert_eq!(OPENAI_FALLBACK_SUMMARIZER_MODEL, "gpt-4.1-mini");

    // Empty env uses Gemini defaults with no key.
    let empty_cfg = AppConfig::from_map(&HashMap::new()).unwrap();
    assert_eq!(empty_cfg.summarizer_api_url, DEFAULT_SUMMARIZER_API_URL);
    assert_eq!(empty_cfg.summarizer_model, DEFAULT_SUMMARIZER_MODEL);
    assert_eq!(empty_cfg.summarizer_api_key, None);
    assert_eq!(
        empty_cfg.effective_summarizer_config(),
        (
            DEFAULT_SUMMARIZER_API_URL.to_string(),
            None,
            DEFAULT_SUMMARIZER_MODEL.to_string(),
        )
    );

    // GEMINI_API_KEY resolves for default Gemini endpoint.
    let mut gemini_env = HashMap::new();
    gemini_env.insert("GEMINI_API_KEY".into(), "gm-key".into());
    let gemini_cfg = AppConfig::from_map(&gemini_env).unwrap();
    assert_eq!(gemini_cfg.summarizer_api_url, DEFAULT_SUMMARIZER_API_URL);
    assert_eq!(gemini_cfg.summarizer_model, DEFAULT_SUMMARIZER_MODEL);
    assert_eq!(gemini_cfg.summarizer_api_key.as_deref(), Some("gm-key"));

    // GOOGLE_API_KEY also counts as Gemini key and wins over OPENAI_API_KEY.
    let mut both_env = HashMap::new();
    both_env.insert("GOOGLE_API_KEY".into(), "goog-key".into());
    both_env.insert("OPENAI_API_KEY".into(), "sk-oa".into());
    let both_cfg = AppConfig::from_map(&both_env).unwrap();
    assert_eq!(both_cfg.summarizer_api_url, DEFAULT_SUMMARIZER_API_URL);
    assert_eq!(both_cfg.summarizer_model, DEFAULT_SUMMARIZER_MODEL);
    assert_eq!(both_cfg.summarizer_api_key.as_deref(), Some("goog-key"));

    // Only OPENAI_API_KEY with no overrides falls back cleanly to OpenAI endpoint and model.
    let mut openai_only = HashMap::new();
    openai_only.insert("OPENAI_API_KEY".into(), "sk-only".into());
    let openai_cfg = AppConfig::from_map(&openai_only).unwrap();
    assert_eq!(
        openai_cfg.summarizer_api_url,
        OPENAI_FALLBACK_SUMMARIZER_API_URL
    );
    assert_eq!(openai_cfg.summarizer_model, OPENAI_FALLBACK_SUMMARIZER_MODEL);
    assert_eq!(openai_cfg.summarizer_api_key.as_deref(), Some("sk-only"));

    // Explicit SUMMARIZER_MODEL prevents fallback and never sends OPENAI_API_KEY to Google.
    let mut model_override = HashMap::new();
    model_override.insert("OPENAI_API_KEY".into(), "sk-only".into());
    model_override.insert("SUMMARIZER_MODEL".into(), "gemini-2.5-flash".into());
    let model_cfg = AppConfig::from_map(&model_override).unwrap();
    assert_eq!(model_cfg.summarizer_api_url, DEFAULT_SUMMARIZER_API_URL);
    assert_eq!(model_cfg.summarizer_model, "gemini-2.5-flash");
    assert_eq!(model_cfg.summarizer_api_key, None);

    // Explicit OpenAI URL resolves OPENAI_API_KEY when SUMMARIZER_API_KEY is omitted.
    let mut explicit_openai_url = HashMap::new();
    explicit_openai_url.insert("GEMINI_API_KEY".into(), "gm-key".into());
    explicit_openai_url.insert("OPENAI_API_KEY".into(), "sk-oa".into());
    explicit_openai_url.insert(
        "SUMMARIZER_API_URL".into(),
        "https://api.openai.com/v1/chat/completions".into(),
    );
    let eo_cfg = AppConfig::from_map(&explicit_openai_url).unwrap();
    assert_eq!(
        eo_cfg.summarizer_api_url,
        "https://api.openai.com/v1/chat/completions"
    );
    assert_eq!(eo_cfg.summarizer_api_key.as_deref(), Some("sk-oa"));

    // Arbitrary custom endpoint does not leak GEMINI_API_KEY or OPENAI_API_KEY.
    let mut custom_no_key = HashMap::new();
    custom_no_key.insert("GEMINI_API_KEY".into(), "gm-key".into());
    custom_no_key.insert("OPENAI_API_KEY".into(), "sk-oa".into());
    custom_no_key.insert(
        "SUMMARIZER_API_URL".into(),
        "https://custom.proxy.example/v1/chat/completions?target=api.openai.com".into(),
    );
    let custom_cfg = AppConfig::from_map(&custom_no_key).unwrap();
    assert_eq!(custom_cfg.summarizer_api_key, None);

    // Explicit SUMMARIZER_API_KEY always wins even on custom endpoint.
    custom_no_key.insert("SUMMARIZER_API_KEY".into(), "ck-explicit".into());
    let custom_with_key = AppConfig::from_map(&custom_no_key).unwrap();
    assert_eq!(
        custom_with_key.summarizer_api_key.as_deref(),
        Some("ck-explicit")
    );

    // SQLite entries: partial map with only openai_api_key falls back safely.
    let mut entries_oa: HashMap<String, Option<String>> = HashMap::new();
    entries_oa.insert("openai_api_key".into(), Some("sk-db".into()));
    let db_oa = AppConfig::from_settings_entries(
        PathBuf::from("/tmp/a.db"),
        PathBuf::from("/tmp/a.sock"),
        &entries_oa,
    )
    .unwrap();
    assert_eq!(db_oa.summarizer_api_url, OPENAI_FALLBACK_SUMMARIZER_API_URL);
    assert_eq!(db_oa.summarizer_model, OPENAI_FALLBACK_SUMMARIZER_MODEL);
    assert_eq!(db_oa.summarizer_api_key.as_deref(), Some("sk-db"));

    // SQLite entries: explicit None for summarizer_api_key stays None on AppConfig
    // while effective_summarizer_config resolves the matching provider key.
    let mut entries_cleared: HashMap<String, Option<String>> = HashMap::new();
    entries_cleared.insert("openai_api_key".into(), Some("sk-db".into()));
    entries_cleared.insert("summarizer_api_key".into(), None);
    let db_cleared = AppConfig::from_settings_entries(
        PathBuf::from("/tmp/b.db"),
        PathBuf::from("/tmp/b.sock"),
        &entries_cleared,
    )
    .unwrap();
    assert_eq!(
        db_cleared.summarizer_api_url,
        OPENAI_FALLBACK_SUMMARIZER_API_URL
    );
    assert_eq!(
        db_cleared.summarizer_model,
        OPENAI_FALLBACK_SUMMARIZER_MODEL
    );
    assert_eq!(db_cleared.summarizer_api_key, None);
    assert_eq!(
        db_cleared.effective_summarizer_config(),
        (
            OPENAI_FALLBACK_SUMMARIZER_API_URL.to_string(),
            Some("sk-db".to_string()),
            OPENAI_FALLBACK_SUMMARIZER_MODEL.to_string(),
        )
    );

    // SQLite entries: explicit Gemini URL with only openai_api_key does not send sk-db to Google.
    let mut entries_gemini_oa: HashMap<String, Option<String>> = HashMap::new();
    entries_gemini_oa.insert("openai_api_key".into(), Some("sk-db".into()));
    entries_gemini_oa.insert(
        "summarizer_api_url".into(),
        Some(DEFAULT_SUMMARIZER_API_URL.into()),
    );
    entries_gemini_oa.insert("summarizer_api_key".into(), None);
    let db_gemini_oa = AppConfig::from_settings_entries(
        PathBuf::from("/tmp/c.db"),
        PathBuf::from("/tmp/c.sock"),
        &entries_gemini_oa,
    )
    .unwrap();
    assert_eq!(db_gemini_oa.summarizer_api_url, DEFAULT_SUMMARIZER_API_URL);
    assert_eq!(db_gemini_oa.effective_summarizer_config().1, None);
}

#[test]
fn legacy_openai_summarizer_model_only_applies_to_openai_endpoint() {
    use hypersession_core::config::{
        DEFAULT_SUMMARIZER_API_URL, DEFAULT_SUMMARIZER_MODEL, OPENAI_FALLBACK_SUMMARIZER_API_URL,
    };

    // With GEMINI_API_KEY and no explicit SUMMARIZER_API_URL/SUMMARIZER_MODEL,
    // legacy OPENAI_SUMMARIZER_MODEL must not be paired with Google's Gemini endpoint.
    let mut gemini_with_legacy = HashMap::new();
    gemini_with_legacy.insert("GEMINI_API_KEY".into(), "gm-key".into());
    gemini_with_legacy.insert("OPENAI_SUMMARIZER_MODEL".into(), "gpt-4o-mini".into());
    let cfg_gemini = AppConfig::from_map(&gemini_with_legacy).unwrap();
    assert_eq!(cfg_gemini.summarizer_api_url, DEFAULT_SUMMARIZER_API_URL);
    assert_eq!(cfg_gemini.summarizer_model, DEFAULT_SUMMARIZER_MODEL);
    assert_eq!(cfg_gemini.summarizer_api_key.as_deref(), Some("gm-key"));

    // With explicit OpenAI endpoint and no SUMMARIZER_MODEL, legacy OPENAI_SUMMARIZER_MODEL applies.
    let mut explicit_openai = HashMap::new();
    explicit_openai.insert("GEMINI_API_KEY".into(), "gm-key".into());
    explicit_openai.insert("OPENAI_API_KEY".into(), "sk-oa".into());
    explicit_openai.insert(
        "SUMMARIZER_API_URL".into(),
        OPENAI_FALLBACK_SUMMARIZER_API_URL.into(),
    );
    explicit_openai.insert("OPENAI_SUMMARIZER_MODEL".into(), "gpt-4o-mini".into());
    let cfg_openai = AppConfig::from_map(&explicit_openai).unwrap();
    assert_eq!(
        cfg_openai.summarizer_api_url,
        OPENAI_FALLBACK_SUMMARIZER_API_URL
    );
    assert_eq!(cfg_openai.summarizer_model, "gpt-4o-mini");
    assert_eq!(cfg_openai.summarizer_api_key.as_deref(), Some("sk-oa"));

    // With only OPENAI_API_KEY (fallback to OpenAI), legacy OPENAI_SUMMARIZER_MODEL applies.
    let mut fallback_openai = HashMap::new();
    fallback_openai.insert("OPENAI_API_KEY".into(), "sk-only".into());
    fallback_openai.insert("OPENAI_SUMMARIZER_MODEL".into(), "gpt-4o-mini".into());
    let cfg_fallback = AppConfig::from_map(&fallback_openai).unwrap();
    assert_eq!(
        cfg_fallback.summarizer_api_url,
        OPENAI_FALLBACK_SUMMARIZER_API_URL
    );
    assert_eq!(cfg_fallback.summarizer_model, "gpt-4o-mini");
    assert_eq!(cfg_fallback.summarizer_api_key.as_deref(), Some("sk-only"));

    // With no keys and no overrides, default Gemini endpoint must not receive OpenAI model name.
    let mut no_keys_legacy = HashMap::new();
    no_keys_legacy.insert("OPENAI_SUMMARIZER_MODEL".into(), "gpt-4o-mini".into());
    let cfg_no_keys = AppConfig::from_map(&no_keys_legacy).unwrap();
    assert_eq!(cfg_no_keys.summarizer_api_url, DEFAULT_SUMMARIZER_API_URL);
    assert_eq!(cfg_no_keys.summarizer_model, DEFAULT_SUMMARIZER_MODEL);
    assert_eq!(cfg_no_keys.summarizer_api_key, None);
}

#[test]
fn log_path_for_db_places_hypersession_log_alongside_db() {
    use hypersession_core::log_path_for_db;
    use std::path::Path;

    assert_eq!(
        log_path_for_db(Path::new("/home/daap/.local/state/hypersession/hypersession.db")),
        Path::new("/home/daap/.local/state/hypersession/hypersession.log")
    );
    assert_eq!(
        log_path_for_db(Path::new("/tmp/custom/hs.db")),
        Path::new("/tmp/custom/hypersession.log")
    );
    assert_eq!(
        log_path_for_db(Path::new("hypersession.db")),
        Path::new("hypersession.log")
    );
}

#[test]
fn parse_shortcut_normalizes_and_validates() {
    use hypersession_core::parse_shortcut;

    let s = parse_shortcut("super+§").unwrap();
    assert_eq!(s.canonical(), "super+section");
    assert_eq!(s.kitty_chord(), "super+section");
    assert_eq!(s.hyprland_mods_and_key(), ("SUPER".into(), "section".into()));
    assert_eq!(s.sway_chord(), "$mod+section");

    let s2 = parse_shortcut("SUPER + Shift + H").unwrap();
    assert_eq!(s2.canonical(), "super+shift+h");
    assert_eq!(s2.hyprland_mods_and_key(), ("SUPER SHIFT".into(), "H".into()));
    assert_eq!(s2.sway_chord(), "$mod+Shift+h");

    let s3 = parse_shortcut("home").unwrap();
    assert_eq!(s3.canonical(), "home");
    assert_eq!(s3.hyprland_mods_and_key(), ("".into(), "Home".into()));

    let s4 = parse_shortcut("shift+Control+meta+super+tab").unwrap();
    assert_eq!(s4.canonical(), "super+ctrl+shift+tab");
    assert_eq!(s4.hyprland_mods_and_key(), ("SUPER CTRL SHIFT".into(), "Tab".into()));

    for bad in [
        "",
        "   ",
        "super+",
        "+h",
        "super",
        "super+foo bar",
        "super+h;rm -rf /",
        "super+\"h\"",
        "super+'h'",
        "super+h\n",
        "bogus+h",
    ] {
        assert!(parse_shortcut(bad).is_err(), "expected error for {bad:?}");
    }
}

#[test]
fn prompt_clarification_mode_defaults_to_live_and_parses_env_and_settings() {
    use hypersession_core::PromptClarificationMode;

    let empty = HashMap::new();
    let default_cfg = AppConfig::from_map(&empty).unwrap();
    assert_eq!(default_cfg.prompt_clarification_mode, PromptClarificationMode::Live);
    assert_eq!(PromptClarificationMode::default(), PromptClarificationMode::Live);
    assert_eq!(PromptClarificationMode::Live.as_str(), "live");
    assert_eq!(PromptClarificationMode::Supervisor.as_str(), "supervisor");
    assert_eq!(
        PromptClarificationMode::Live.other(),
        PromptClarificationMode::Supervisor
    );
    assert_eq!(
        PromptClarificationMode::Supervisor.other(),
        PromptClarificationMode::Live
    );

    let mut env = HashMap::new();
    env.insert("PROMPT_CLARIFICATION_MODE".into(), "SUPERVISOR".into());
    let sup_cfg = AppConfig::from_map(&env).unwrap();
    assert_eq!(
        sup_cfg.prompt_clarification_mode,
        PromptClarificationMode::Supervisor
    );

    let mut bad_env = HashMap::new();
    bad_env.insert("PROMPT_CLARIFICATION_MODE".into(), "hybrid".into());
    assert!(AppConfig::from_map(&bad_env).is_err());

    let entries: HashMap<String, Option<String>> = sup_cfg
        .settings_entries()
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
    assert_eq!(
        entries.get("prompt_clarification_mode"),
        Some(&Some("supervisor".to_string()))
    );
    let roundtrip = AppConfig::from_settings_entries(
        default_cfg.db_path.clone(),
        default_cfg.socket_path.clone(),
        &entries,
    )
    .unwrap();
    assert_eq!(
        roundtrip.prompt_clarification_mode,
        PromptClarificationMode::Supervisor
    );
}

#[test]
fn chrome_config_defaults_and_env_overrides() {
    use hypersession_core::default_chrome_socket_path;

    assert_eq!(
        default_chrome_socket_path(Some("/run/user/1000")),
        PathBuf::from("/run/user/1000/hypersession-chrome.sock")
    );
    let fallback = default_chrome_socket_path(None);
    let fallback_str = fallback.to_string_lossy();
    assert!(
        fallback_str.starts_with("/tmp/hypersession-chrome-") && fallback_str.ends_with(".sock"),
        "unexpected fallback socket path: {fallback_str}"
    );
    assert_eq!(default_chrome_socket_path(Some("   ")), fallback);

    // Defaults derive chrome_socket_path as sibling of socket_path.
    let defaults = AppConfig::defaults(
        PathBuf::from("/tmp/hs/hs.db"),
        PathBuf::from("/tmp/hs/hs.sock"),
    );
    assert_eq!(defaults.chrome_bin, None);
    assert_eq!(
        defaults.chrome_socket_path,
        PathBuf::from("/tmp/hs/hypersession-chrome.sock")
    );

    // from_map honors CHROME_BIN and HYPERSESSION_CHROME_SOCKET.
    let mut env = HashMap::new();
    env.insert("XDG_RUNTIME_DIR".into(), "/run/user/42".into());
    let cfg_default = AppConfig::from_map(&env).unwrap();
    assert_eq!(cfg_default.chrome_bin, None);
    assert_eq!(
        cfg_default.chrome_socket_path,
        PathBuf::from("/run/user/42/hypersession-chrome.sock")
    );

    env.insert("CHROME_BIN".into(), "/opt/chrome/google-chrome".into());
    env.insert(
        "HYPERSESSION_CHROME_SOCKET".into(),
        "/tmp/custom-chrome.sock".into(),
    );
    let cfg_override = AppConfig::from_map(&env).unwrap();
    assert_eq!(
        cfg_override.chrome_bin,
        Some(PathBuf::from("/opt/chrome/google-chrome"))
    );
    assert_eq!(
        cfg_override.chrome_socket_path,
        PathBuf::from("/tmp/custom-chrome.sock")
    );
}

#[test]
fn bootstrap_from_store_applies_chrome_env_on_existing_db() {
    use hypersession_core::Store;

    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("existing.db");
    let sock_path = dir.path().join("hs.sock");
    let store = Store::open(&db_path).unwrap();

    // Seed existing SQLite settings table.
    let initial = AppConfig::defaults(db_path.clone(), sock_path.clone());
    store.save_settings(&initial).unwrap();
    assert!(store.has_settings().unwrap());

    // Without overrides, uses default runtime dir from process_env.
    let mut env_default = HashMap::new();
    env_default.insert("XDG_RUNTIME_DIR".into(), "/run/user/999".into());
    let loaded_default = AppConfig::bootstrap_from_store(
        &store,
        db_path.clone(),
        sock_path.clone(),
        &[],
        &env_default,
    )
    .unwrap();
    assert_eq!(loaded_default.chrome_bin, None);
    assert_eq!(
        loaded_default.chrome_socket_path,
        PathBuf::from("/run/user/999/hypersession-chrome.sock")
    );

    // With CHROME_BIN and HYPERSESSION_CHROME_SOCKET in process_env, honors them even on existing DB.
    let mut env_override = HashMap::new();
    env_override.insert("CHROME_BIN".into(), "/usr/local/bin/my-chrome".into());
    env_override.insert(
        "HYPERSESSION_CHROME_SOCKET".into(),
        "/tmp/override-chrome.sock".into(),
    );
    let loaded_override = AppConfig::bootstrap_from_store(
        &store,
        db_path,
        sock_path,
        &[],
        &env_override,
    )
    .unwrap();
    assert_eq!(
        loaded_override.chrome_bin,
        Some(PathBuf::from("/usr/local/bin/my-chrome"))
    );
    assert_eq!(
        loaded_override.chrome_socket_path,
        PathBuf::from("/tmp/override-chrome.sock")
    );
}

#[test]
fn elevenlabs_turn_eagerness_normalizes_validates_and_roundtrips() {
    use hypersession_core::{
        DEFAULT_ELEVENLABS_TURN_EAGERNESS, ELEVENLABS_REALTIME_VOICE_FALLBACK_OPTIONS,
        normalize_elevenlabs_turn_eagerness,
    };

    assert_eq!(DEFAULT_ELEVENLABS_TURN_EAGERNESS, "low");
    assert_eq!(normalize_elevenlabs_turn_eagerness("low"), Some("low"));
    assert_eq!(normalize_elevenlabs_turn_eagerness(" MEDIUM "), Some("medium"));
    assert_eq!(normalize_elevenlabs_turn_eagerness("High"), Some("high"));
    assert_eq!(normalize_elevenlabs_turn_eagerness("auto"), None);
    assert_eq!(normalize_elevenlabs_turn_eagerness(""), None);

    // Static voice fallbacks include ElevenLabs' "default" while preserving "brian" as default config.
    assert!(
        ELEVENLABS_REALTIME_VOICE_FALLBACK_OPTIONS
            .iter()
            .any(|c| c.value == "default")
    );
    assert!(
        ELEVENLABS_REALTIME_VOICE_FALLBACK_OPTIONS
            .iter()
            .any(|c| c.value == "brian")
    );

    let mut env = HashMap::new();
    env.insert("ELEVENLABS_TURN_EAGERNESS".into(), " HIGH ".into());
    let cfg = AppConfig::from_map(&env).unwrap();
    assert_eq!(cfg.elevenlabs_turn_eagerness, "high");

    let mut bad_env = HashMap::new();
    bad_env.insert("ELEVENLABS_TURN_EAGERNESS".into(), "auto".into());
    assert!(AppConfig::from_map(&bad_env).is_err());

    let entries: HashMap<String, Option<String>> = cfg
        .settings_entries()
        .into_iter()
        .map(|(k, v)| (k.to_string(), v))
        .collect();
    assert_eq!(
        entries.get("elevenlabs_turn_eagerness"),
        Some(&Some("high".to_string()))
    );
    let roundtrip = AppConfig::from_settings_entries(
        cfg.db_path.clone(),
        cfg.socket_path.clone(),
        &entries,
    )
    .unwrap();
    assert_eq!(roundtrip.elevenlabs_turn_eagerness, "high");

    let mut bad_entries = HashMap::new();
    bad_entries.insert("elevenlabs_turn_eagerness".into(), Some("turbo".into()));
    assert!(
        AppConfig::from_settings_entries(
            cfg.db_path.clone(),
            cfg.socket_path.clone(),
            &bad_entries,
        )
        .is_err()
    );
}
