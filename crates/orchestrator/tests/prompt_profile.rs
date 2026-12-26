use std::path::PathBuf;

use hypersession_core::{
    Agent, AgentCli, AgentStatus, AppConfig, OrchestratorMessage, OrchestratorRole,
    PromptClarificationMode, Store, ToolSpec, TurnSummarizer, VoiceProvider,
};
use hypersession_orchestrator::{
    COMPACT_KEEP_RECENT_ENTRIES, COMPACT_MIN_UNCOMPACTED_ENTRIES, PromptContext, PromptProfile,
    UltraBriefBilingualProfile, build_session_config, build_session_config_with_mode,
    compact_orchestrator_history, format_conversation_history,
};
use serde_json::json;

fn sample_agent(id: &str, name: &str, status: AgentStatus, summary: Option<&str>) -> Agent {
    Agent {
        id: id.to_string(),
        cli: AgentCli::Omp,
        name: name.to_string(),
        adopted: false,
        pid: 1234,
        proc_start_time: Some(10),
        kitty_socket: None,
        kitty_window_id: None,
        session_id: None,
        session_name: None,
        transcript_path: None,
        repo_path: PathBuf::from("/tmp/repo"),
        worktree_path: None,
        branch_name: Some("feat/test".to_string()),
        model: None,
        effort: None,
        status,
        previous_status: None,
        attention_since: None,
        last_summary: summary.map(str::to_string),
        needs_from_user: None,
        pending_question: None,
        last_turn_source: None,
        last_cursor: None,
        created_at: "2026-01-01T00:00:00Z".to_string(),
        updated_at: "2026-01-01T00:00:00Z".to_string(),
    }
}

#[test]
fn ultra_brief_profile_emits_required_rules_and_dynamic_state() {
    let w1 = sample_agent("w1", "Auth", AgentStatus::Running, Some("Refactoring JWT"));
    let mut w2 = sample_agent("w2", "Billing", AgentStatus::NeedsInput, None);
    w2.needs_from_user = Some("Approve rename?".to_string());
    let w_archived = sample_agent("w3", "Old", AgentStatus::Archived, Some("Done"));

    let profile = UltraBriefBilingualProfile;

    let messages = vec![
        OrchestratorMessage {
            id: "m-1".into(),
            role: OrchestratorRole::User,
            text: "Check auth".into(),
            tool_name: None,
            tool_ok: None,
            provider: Some(VoiceProvider::Openai),
            created_at: "2026-01-01T00:00:01Z".into(),
            updated_at: "2026-01-01T00:00:01Z".into(),
        },
        OrchestratorMessage {
            id: "m-2".into(),
            role: OrchestratorRole::Assistant,
            text: "Dispatched.".into(),
            tool_name: None,
            tool_ok: None,
            provider: Some(VoiceProvider::Openai),
            created_at: "2026-01-01T00:00:02Z".into(),
            updated_at: "2026-01-01T00:00:02Z".into(),
        },
    ];
    let history = format_conversation_history(&messages, 4000).unwrap();
    assert!(history.contains("[User] Check auth"));
    assert!(history.contains("[Orchestrator] Dispatched."));

    let ctx = PromptContext {
        agents: vec![w1, w2, w_archived],
        focused_agent_id: Some("w1".to_string()),
        history_summary: None,
        history_text: Some(history),
        resumed_from_sleep: true,
        recent_projects: Vec::new(),
        prompt_clarification_mode: PromptClarificationMode::Live,
    };

    let instructions = profile.build_instructions(&ctx);
    assert!(instructions.contains("Voice & Brevity (STRICT):"));
    assert!(instructions.contains("NEVER to prompts or messages sent to Agents"));
    assert!(instructions.contains("quick back-and-forth coordination turns brief aloud (~10–15 words"));
    assert!(instructions.contains("summarizing an Agent's conversation state or progress"));
    assert!(instructions.contains("explain something in depth or clear up confusion"));
    assert!(instructions.contains("1 to 3 words"));
    assert!(instructions.contains("Reserve fuller spoken replies"));
    assert!(instructions.contains("reply solely with \"Vas-y.\" or \"OK, let's go.\"."));
    assert!(instructions.contains("call tools silently with no spoken preamble"));
    assert!(instructions.contains("wait for the user to drive"));
    assert!(instructions.contains("never volunteer suggestions, alternatives, next steps, or offers to act"));
    assert!(!instructions.contains("Bien sûr"));
    assert!(!instructions.contains("D'accord, je vais"));
    assert!(!instructions.contains("c'est parti"));
    assert!(instructions.contains("Focus-Default Dictation"));
    assert!(instructions.contains("without requiring meta phrasing"));
    assert!(instructions.contains("list_projects"));
    assert!(instructions.contains("list_models"));
    assert!(instructions.contains("list_agents"));
    assert!(instructions.contains("no Agent has Focus"));
    assert!(instructions.contains("without asking the user to repeat the task"));
    assert!(instructions.contains("mid-thought pauses"));
    assert!(instructions.contains("dispatching prematurely"));
    assert!(instructions.contains("high-level clarifying questions"));
    assert!(instructions.contains("underspecified or ambiguous"));
    assert!(instructions.contains("clearly finished explaining"));
    assert!(!instructions.to_lowercase().contains("head-start"));
    assert!(!instructions.to_lowercase().contains("head start"));
    assert!(!instructions.contains("without editing code yet"));
    assert!(!instructions.contains("get_agent_diff"));
    assert!(instructions.contains("NO Over-Summarizing"));
    assert!(instructions.contains("NEVER compress"));
    assert!(instructions.contains("do NOT wait until the Agent finishes"));
    assert!(instructions.contains("agy` ingests dispatched messages mid-turn"));
    assert!(instructions.contains("mode: \"queue\""));
    assert!(instructions.contains("`dispatch_to_agent` and `call_skill` default to `mode: \"steer\"`"));
    assert!(instructions.contains("Pull-Based Attention Queue"));
    assert!(instructions.contains("Never announce Agent updates unsolicited"));
    assert!(instructions.contains("only when the user explicitly asks to move on"));
    assert!(instructions.contains("call `drain_attention_queue`"));
    assert!(instructions.contains("On `focus_next` (1 or more other candidates)"));
    assert!(instructions.contains("without asking permission"));
    assert!(!instructions.contains("On `briefing`"));
    assert!(instructions.contains("On `none` (0 other candidates)"));
    assert!(instructions.contains("currently `Running` Agents"));
    assert!(instructions.contains("restate the context"));
    assert!(instructions.contains("call `switch_focus` when answering a question about a specific Agent"));
    assert!(instructions.contains("Current Focus: Auth (w1)"));
    assert!(instructions.contains("Auth [FOCUS]"));
    assert!(instructions.contains("Billing (id=w2"));
    assert!(!instructions.contains("Old (id=w3"));
    assert!(!instructions.contains("Pending Attention Queue:"));
    assert!(instructions.contains("Session resumed from idle standby"));
    assert!(instructions.contains("[User] Check auth"));
    assert!(instructions.contains("immediately call `create_agent` without `prompt`"));
    assert!(instructions.contains("never ask for a model or a task first"));
    assert!(instructions.contains("same utterance"));
    assert!(instructions.contains("reset_agent_branch"));
    assert!(instructions.contains("branchName"));
    assert!(instructions.contains("baseBranch"));
    assert!(instructions.contains("call_skill"));
    assert!(instructions.contains("pending_question"));
    assert!(instructions.contains("Pass `option`"));
    assert!(instructions.contains("`browser`"));
    assert!(instructions.contains("explicit user request or when directly helpful"));
    assert!(instructions.contains("NEVER call `action: \"close\"` spontaneously"));
    assert!(instructions.contains("\"Ouvert.\""));
    assert!(instructions.contains("\"Opened.\""));
    assert!(instructions.contains("\"Fermé.\""));
    assert!(instructions.contains("\"Closed.\""));
    assert!(instructions.contains("\"Caché.\""));
    assert!(instructions.contains("\"Hidden.\""));
    assert!(instructions.contains("without reading raw URLs aloud unless asked"));

    let mut w_needs = sample_agent("w4", "Db", AgentStatus::NeedsInput, Some("Waiting"));
    w_needs.pending_question = Some(hypersession_core::PendingQuestion {
        request_id: "q-db".into(),
        question: "Which database?".into(),
        options: vec![
            hypersession_core::QuestionOption {
                id: "sqlite".into(),
                label: "SQLite".into(),
                description: None,
                selected: false,
            },
            hypersession_core::QuestionOption {
                id: "postgres".into(),
                label: "Postgres".into(),
                description: None,
                selected: false,
            },
        ],
        multi_select: false,
        questions: Vec::new(),
        current_index: 0,
        answered: Vec::new(),
        raw_html: None,
        created_at: "2026-01-01T00:00:00Z".into(),
    });
    let ctx_needs = PromptContext {
        agents: vec![w_needs],
        focused_agent_id: Some("w4".to_string()),
        ..Default::default()
    };
    let rendered = profile.build_instructions(&ctx_needs);
    assert!(
        rendered.contains("[question: Which database? | options: 1. SQLite, 2. Postgres]"),
        "rendered prompt missing numbered pending_question options: {rendered}"
    );
}

#[test]
fn build_session_config_reads_live_store_state_and_history() {
    let store = Store::open_in_memory().expect("in-memory store");
    let mut w = sample_agent("w1", "Nav", AgentStatus::NeedsInput, Some("Need approval"));
    w.needs_from_user = Some("Approve?".to_string());
    store.upsert_agent(&w).unwrap();
    store.set_focus(Some("w1")).unwrap();
    store
        .append_orchestrator_message(&OrchestratorMessage {
            id: "m1".to_string(),
            role: OrchestratorRole::User,
            text: "How is Nav doing?".to_string(),
            tool_name: None,
            tool_ok: None,
            provider: Some(VoiceProvider::Openai),
            created_at: "2026-01-01T00:00:00Z".to_string(),
            updated_at: "2026-01-01T00:00:00Z".to_string(),
        })
        .unwrap();

    let tools = vec![ToolSpec {
        name: "list_agents".to_string(),
        description: "List agents".to_string(),
        parameters: json!({ "type": "object", "properties": {}, "required": [] }),
        group: "agents_read".to_string(),
    }];

    let cfg = build_session_config(&UltraBriefBilingualProfile, &store, tools.clone(), true);
    assert_eq!(cfg.tools, tools);
    assert!(cfg.instructions.contains("Current Focus: Nav (w1)"));
    assert!(cfg.instructions.contains("Active Agents:"));
    assert!(cfg.instructions.contains("Nav [FOCUS] (id=w1, cli=omp, status=needs_input"));
    assert!(!cfg.instructions.contains("Pending Attention Queue:"));
    assert!(cfg.instructions.contains("How is Nav doing?"));
    assert!(cfg.instructions.contains("Session resumed from idle standby"));
}

struct CustomTestProfile;

impl PromptProfile for CustomTestProfile {
    fn build_instructions(&self, ctx: &PromptContext) -> String {
        format!(
            "CUSTOM: agents={}, focus={:?}",
            ctx.agents.len(),
            ctx.focused_agent_id
        )
    }
}

#[test]
fn custom_prompt_profile_replaces_instructions() {
    let store = Store::open_in_memory().expect("in-memory store");
    let cfg = build_session_config(&CustomTestProfile, &store, vec![], false);
    assert_eq!(cfg.instructions, "CUSTOM: agents=0, focus=None");
}

#[tokio::test]
async fn compact_orchestrator_history_thresholds_cursor_and_resume_prompt_rendering() {
    let store = Store::open_in_memory().expect("in-memory store");
    let summarizer = TurnSummarizer::new(
        "http://127.0.0.1:1/v1/chat/completions".into(),
        None,
        "gpt-4.1-mini".into(),
    );

    // Below threshold (11 short entries < 12 entries and < 2000 chars): no compaction.
    for i in 1..COMPACT_MIN_UNCOMPACTED_ENTRIES {
        store
            .append_orchestrator_message(&OrchestratorMessage {
                id: format!("m{i:02}"),
                role: if i % 2 == 1 {
                    OrchestratorRole::User
                } else {
                    OrchestratorRole::Assistant
                },
                text: format!("short turn {i}"),
                tool_name: None,
                tool_ok: None,
                provider: Some(VoiceProvider::Gemini),
                created_at: format!("2026-01-01T00:00:{i:02}Z"),
                updated_at: format!("2026-01-01T00:00:{i:02}Z"),
            })
            .unwrap();
    }
    assert!(!compact_orchestrator_history(&store, &summarizer).await.unwrap());
    assert_eq!(store.get_orchestrator_history_summary().unwrap(), None);

    // Push to threshold (12 entries): compacts oldest 6, keeps newest 6 verbatim.
    let i = COMPACT_MIN_UNCOMPACTED_ENTRIES;
    store
        .append_orchestrator_message(&OrchestratorMessage {
            id: format!("m{i:02}"),
            role: OrchestratorRole::Assistant,
            text: format!("short turn {i}"),
            tool_name: None,
            tool_ok: None,
            provider: Some(VoiceProvider::Gemini),
            created_at: format!("2026-01-01T00:00:{i:02}Z"),
            updated_at: format!("2026-01-01T00:00:{i:02}Z"),
        })
        .unwrap();

    assert!(compact_orchestrator_history(&store, &summarizer).await.unwrap());
    let (summary, cursor) = store
        .get_orchestrator_history_summary()
        .unwrap()
        .expect("summary and cursor persisted");
    assert!(summary.contains("short turn 1"));
    assert_eq!(
        cursor,
        format!("m{:02}", COMPACT_MIN_UNCOMPACTED_ENTRIES - COMPACT_KEEP_RECENT_ENTRIES)
    );

    let cfg = build_session_config(&UltraBriefBilingualProfile, &store, vec![], true);
    let summary_pos = cfg
        .instructions
        .find("Earlier conversation summary:")
        .expect("summary header present");
    let recent_pos = cfg
        .instructions
        .find("Recent conversation context (oldest to newest):")
        .expect("recent header present");
    assert!(summary_pos < recent_pos);

    let recent_section = &cfg.instructions[recent_pos..];
    assert!(
        !recent_section.contains("short turn 1\n"),
        "compacted message should not appear in recent section"
    );
    assert!(recent_section.contains("short turn 7"));
    assert!(recent_section.contains("short turn 12"));

    // Only 6 post-cursor messages remain, so re-running compaction is a no-op.
    assert!(!compact_orchestrator_history(&store, &summarizer).await.unwrap());
}

#[test]
fn ultra_brief_profile_renders_recent_projects_as_partial_list_only_when_present() {
    let profile = UltraBriefBilingualProfile;

    let empty_ctx = PromptContext::default();
    let empty_instructions = profile.build_instructions(&empty_ctx);
    assert!(
        !empty_instructions.contains("Recent projects"),
        "Recent projects section must be omitted when empty"
    );

    let ctx = PromptContext {
        recent_projects: vec!["hypersession".into(), "gaia".into()],
        ..Default::default()
    };
    let instructions = profile.build_instructions(&ctx);
    assert!(
        instructions.contains("Recent projects (partial list, last 2 used; other projects still exist and can be passed directly to `create_agent` or discovered via `list_projects`): hypersession, gaia"),
        "unexpected Recent projects section in:\n{instructions}"
    );
}

#[test]
fn build_session_config_populates_up_to_five_existing_recent_projects_deduped_and_canonicalized() {
    use hypersession_orchestrator::MAX_RECENT_PROJECTS;

    assert_eq!(MAX_RECENT_PROJECTS, 5);

    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path();

    // Real directories (including a <name>/<name>-main layout).
    let hs_main = base.join("hypersession").join("hypersession-main");
    let gaia = base.join("gaia");
    let alpha = base.join("alpha");
    let beta = base.join("beta");
    let gamma = base.join("gamma");
    let delta = base.join("delta");
    for dir in [&hs_main, &gaia, &alpha, &beta, &gamma, &delta] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let deleted = base.join("deleted-repo");

    let store = Store::open_in_memory().unwrap();
    let entries: Vec<(&str, u32, PathBuf, AgentStatus, &str)> = vec![
        // Oldest valid project (should be evicted by the 5 more recent valid projects).
        ("a0", 100, delta.clone(), AgentStatus::Archived, "2026-12-24T01:00:00Z"),
        ("a1", 101, gamma.clone(), AgentStatus::Archived, "2026-12-24T02:00:00Z"),
        ("a2", 102, beta.clone(), AgentStatus::Archived, "2026-12-24T03:00:00Z"),
        ("a3", 103, alpha.clone(), AgentStatus::Archived, "2026-12-24T04:00:00Z"),
        // Duplicate entry for gaia (older).
        ("a4", 104, gaia.clone(), AgentStatus::Archived, "2026-12-24T05:00:00Z"),
        ("a5", 105, hs_main.clone(), AgentStatus::Running, "2026-12-24T06:00:00Z"),
        // Newer duplicate entry for gaia (must promote gaia without duplicating).
        ("a6", 106, gaia.clone(), AgentStatus::Idle, "2026-12-24T07:00:00Z"),
        // Newest entry points to a deleted directory (must be skipped).
        ("a7", 107, deleted, AgentStatus::Archived, "2026-12-24T08:00:00Z"),
    ];
    for (id, pid, repo_path, status, ts) in entries {
        let mut agent = sample_agent(id, id, status, None);
        agent.pid = pid;
        agent.repo_path = repo_path;
        agent.created_at = ts.into();
        agent.updated_at = ts.into();
        store.upsert_agent(&agent).unwrap();
    }

    let cfg = build_session_config(&UltraBriefBilingualProfile, &store, vec![], false);
    assert!(
        cfg.instructions.contains(
            "Recent projects (partial list, last 5 used; other projects still exist and can be passed directly to `create_agent` or discovered via `list_projects`): gaia, hypersession, alpha, beta, gamma"
        ),
        "unexpected instructions:\n{}",
        cfg.instructions
    );
    assert!(!cfg.instructions.contains("deleted-repo"));
    assert!(!cfg.instructions.contains("delta"));
}

#[test]
fn build_session_config_does_not_starve_when_many_recent_projects_were_deleted() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path();

    let mut valid = Vec::new();
    for name in ["p1", "p2", "p3", "p4", "p5"] {
        let dir = base.join(name);
        std::fs::create_dir_all(&dir).unwrap();
        valid.push((name, dir));
    }

    let store = Store::open_in_memory().unwrap();
    // 5 older valid projects.
    for (idx, (name, dir)) in valid.iter().enumerate() {
        let mut agent = sample_agent(name, name, AgentStatus::Archived, None);
        agent.pid = 200 + idx as u32;
        agent.repo_path = dir.clone();
        let ts = format!("2026-12-24T01:{idx:02}:00Z");
        agent.created_at = ts.clone();
        agent.updated_at = ts;
        store.upsert_agent(&agent).unwrap();
    }
    // 25 newer deleted projects (> 4 * MAX_RECENT_PROJECTS).
    for idx in 0..25 {
        let id = format!("gone-{idx:02}");
        let mut agent = sample_agent(&id, &id, AgentStatus::Archived, None);
        agent.pid = 500 + idx as u32;
        agent.repo_path = base.join(&id);
        let ts = format!("2026-12-24T02:{idx:02}:00Z");
        agent.created_at = ts.clone();
        agent.updated_at = ts;
        store.upsert_agent(&agent).unwrap();
    }

    let cfg = build_session_config(&UltraBriefBilingualProfile, &store, vec![], false);
    assert!(
        cfg.instructions.contains(
            "Recent projects (partial list, last 5 used; other projects still exist and can be passed directly to `create_agent` or discovered via `list_projects`): p5, p4, p3, p2, p1"
        ),
        "unexpected instructions:\n{}",
        cfg.instructions
    );
}

#[test]
fn prompt_renders_all_remaining_questions_for_multi_question_needs_input_agent() {
    use hypersession_core::{PendingQuestion, QuestionItem, QuestionOption};

    let mut w_needs = sample_agent("w-mq", "Alpha", AgentStatus::NeedsInput, Some("Waiting"));
    w_needs.pending_question = Some(PendingQuestion {
        request_id: "mq-1".into(),
        question: "Which DB?".into(),
        options: Vec::new(),
        multi_select: false,
        questions: vec![
            QuestionItem {
                id: None,
                header: Some("DB".into()),
                question: "Which DB?".into(),
                options: vec![
                    QuestionOption {
                        id: "1".into(),
                        label: "SQLite".into(),
                        description: None,
                        selected: false,
                    },
                    QuestionOption {
                        id: "2".into(),
                        label: "Postgres".into(),
                        description: None,
                        selected: false,
                    },
                ],
                multi_select: false,
                recommended: Some(1),
            },
            QuestionItem {
                id: None,
                header: Some("Extras".into()),
                question: "Which extras?".into(),
                options: vec![
                    QuestionOption {
                        id: "1".into(),
                        label: "Auth".into(),
                        description: None,
                        selected: false,
                    },
                    QuestionOption {
                        id: "2".into(),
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
    let ctx = PromptContext {
        agents: vec![w_needs],
        focused_agent_id: Some("w-mq".into()),
        ..Default::default()
    };
    let rendered = UltraBriefBilingualProfile.build_instructions(&ctx);
    assert!(rendered.contains("question by question"), "{rendered}");
    assert!(rendered.contains("answers"), "{rendered}");
    assert!(rendered.contains("Q1/2 [active]: [DB] Which DB?"), "{rendered}");
    assert!(rendered.contains("2. Postgres (Recommended)"), "{rendered}");
    assert!(rendered.contains("Q2/2 [multi-select]: [Extras] Which extras?"), "{rendered}");
}

#[test]
fn prompt_lists_restore_agent_and_renders_interrupted_previous_status() {
    let mut stopped = sample_agent("w-int", "Auth", AgentStatus::Interrupted, Some("Halfway through JWT"));
    stopped.previous_status = Some(AgentStatus::Running);
    let mut stopped_no_prev = sample_agent("w-int2", "Docs", AgentStatus::Interrupted, None);
    stopped_no_prev.previous_status = None;

    let ctx = PromptContext {
        agents: vec![stopped, stopped_no_prev],
        focused_agent_id: None,
        ..Default::default()
    };
    let rendered = UltraBriefBilingualProfile.build_instructions(&ctx);
    assert!(
        rendered.contains("`restore_agent`"),
        "prompt missing restore_agent command:\n{rendered}"
    );
    assert!(
        rendered.contains("status=interrupted, previous_status=running"),
        "prompt missing interrupted previous_status context:\n{rendered}"
    );
    assert!(
        rendered.contains("Docs (id=w-int2, cli=omp, status=interrupted, repo="),
        "prompt should omit previous_status when absent:\n{rendered}"
    );
    assert!(
        rendered.contains("`Interrupted` Agents can be inspected"),
        "prompt missing Interrupted Agent guidance:\n{rendered}"
    );
}

#[test]
fn ultra_brief_profile_orders_active_agents_by_attention_priority_without_duplicate_queue() {
    let mut idle = sample_agent("w-idle", "IdleOne", AgentStatus::Idle, Some("Waiting for task"));
    idle.created_at = "2026-01-01T00:00:01Z".into();

    let mut running = sample_agent("w-run", "RunOne", AgentStatus::Running, Some("Editing code"));
    running.created_at = "2026-01-01T00:00:02Z".into();

    let mut completed = sample_agent("w-done", "DoneOne", AgentStatus::Completed, Some("Finished PR"));
    completed.attention_since = Some("2026-01-01T00:02:00Z".into());
    completed.created_at = "2026-01-01T00:00:03Z".into();

    let mut interrupted = sample_agent("w-int", "IntOne", AgentStatus::Interrupted, Some("Lost terminal"));
    interrupted.previous_status = Some(AgentStatus::Running);
    interrupted.attention_since = Some("2026-01-01T00:03:00Z".into());

    let mut failed = sample_agent("w-fail", "FailOne", AgentStatus::Failed, Some("Tests failed"));
    failed.needs_from_user = Some("Inspect error log".into());
    failed.attention_since = Some("2026-01-01T00:04:00Z".into());

    let mut needs_late = sample_agent("w-need-2", "NeedLate", AgentStatus::NeedsInput, Some("Later blocker"));
    needs_late.attention_since = Some("2026-01-01T00:05:00Z".into());
    needs_late.created_at = "2026-01-01T00:00:01Z".into();

    let mut needs_early_b = sample_agent("w-need-1b", "NeedEarlyB", AgentStatus::NeedsInput, Some("Tie B"));
    needs_early_b.attention_since = Some("2026-01-01T00:01:00Z".into());
    needs_early_b.created_at = "2026-01-01T00:00:20Z".into();

    let mut needs_early_a = sample_agent("w-need-1a", "NeedEarlyA", AgentStatus::NeedsInput, Some("Tie A"));
    needs_early_a.attention_since = Some("2026-01-01T00:01:00Z".into());
    needs_early_a.created_at = "2026-01-01T00:00:10Z".into();
    needs_early_a.needs_from_user = Some("Pick an option".into());
    needs_early_a.pending_question = Some(hypersession_core::PendingQuestion {
        request_id: "q-1".into(),
        question: "Continue?".into(),
        options: vec![],
        multi_select: false,
        questions: Vec::new(),
        current_index: 0,
        answered: Vec::new(),
        raw_html: None,
        created_at: "2026-01-01T00:01:00Z".into(),
    });

    let ctx = PromptContext {
        agents: vec![
            idle,
            running,
            completed,
            interrupted,
            failed,
            needs_late,
            needs_early_b,
            needs_early_a,
        ],
        focused_agent_id: Some("w-run".into()),
        ..Default::default()
    };

    let rendered = UltraBriefBilingualProfile.build_instructions(&ctx);
    assert!(
        !rendered.contains("Pending Attention Queue:"),
        "duplicated Pending Attention Queue section must be removed:\n{rendered}"
    );

    let active_section = rendered
        .split("Active Agents:\n")
        .nth(1)
        .expect("Active Agents section present")
        .split("\n\n")
        .next()
        .expect("Active Agents block");
    let lines: Vec<&str> = active_section.lines().collect();
    assert_eq!(lines.len(), 8, "expected 8 active agents:\n{active_section}");

    let expected_order = [
        "NeedEarlyA",
        "NeedEarlyB",
        "NeedLate",
        "FailOne",
        "IntOne",
        "DoneOne",
        "RunOne",
        "IdleOne",
    ];
    for (line, expected_name) in lines.iter().zip(expected_order.iter()) {
        assert!(
            line.starts_with(&format!("- {expected_name}")),
            "expected {expected_name} at this position, got: {line}\nfull section:\n{active_section}"
        );
    }

    // Verify retained metadata fields
    assert!(lines[0].contains("status=needs_input"));
    assert!(lines[0].contains("repo=/tmp/repo"));
    assert!(lines[0].contains("branch=feat/test"));
    assert!(lines[0].contains("Tie A"));
    assert!(lines[0].contains("(needs: Pick an option)"));
    assert!(lines[0].contains("[question: Continue?]"));
    assert!(lines[4].contains("status=interrupted, previous_status=running"));
    assert!(lines[6].contains("RunOne [FOCUS]"));
}

#[test]
fn ultra_brief_profile_emits_live_clarification_and_shared_prompt_hygiene_rules() {
    let profile = UltraBriefBilingualProfile;
    let live_ctx = PromptContext {
        prompt_clarification_mode: PromptClarificationMode::Live,
        ..Default::default()
    };
    let live = profile.build_instructions(&live_ctx);

    // Exception to brevity rule prohibiting suggestions.
    assert!(live.contains("except offering one concise default suggestion during clarification"), "{live}");
    // Shared rules: Q&A separation, selective back-reference resolution, adaptive formatting.
    assert!(live.contains("exploratory"), "{live}");
    assert!(live.contains("back-reference"), "{live}");
    assert!(live.contains("one clean sentence"), "{live}");
    assert!(live.contains("goal, expected behavior, and concise bullet constraints"), "{live}");
    assert!(live.contains("user's original language"), "{live}");
    // Live-mode clarification ownership.
    assert!(live.contains("at most 1 short spoken question per turn"), "{live}");
    assert!(live.contains("two clarification rounds"), "{live}");
    assert!(live.contains("never ask for a final send confirmation"), "{live}");
    assert!(live.contains("pending_question"), "{live}");
    assert!(live.contains("interrupt"), "{live}");

    // Supervisor mode differs from live mode instructions so hot reload detects a change.
    let sup_ctx = PromptContext {
        prompt_clarification_mode: PromptClarificationMode::Supervisor,
        ..Default::default()
    };
    let sup = profile.build_instructions(&sup_ctx);
    assert_ne!(live, sup);
    assert!(sup.contains("exploratory"), "{sup}");
    assert!(sup.contains("back-reference"), "{sup}");
    assert!(
        sup.to_ascii_lowercase().contains("do not ask your own clarifying questions"),
        "supervisor instructions must stay passive on clarification: {sup}"
    );
    assert!(
        sup.contains("needs_clarification"),
        "supervisor instructions must handle needs_clarification payload: {sup}"
    );
    assert!(
        sup.contains("defaultSuggestion") || sup.contains("default_suggestion"),
        "supervisor instructions must speak returned default suggestion aloud: {sup}"
    );
    assert!(
        sup.contains("skip_clarification: true"),
        "supervisor instructions must direct passing skip_clarification: true on direct send requests: {sup}"
    );
    let sup_rule3 = sup
        .split("3. Understanding, Pauses & Clarifying Before Dispatching (Supervisor Mode):")
        .nth(1)
        .and_then(|s| s.split("4. Faithful Agent Instructions").next())
        .expect("supervisor rule 3 section");
    assert!(
        sup_rule3.contains("dispatch_to_agent")
            && sup_rule3.contains("call_skill")
            && sup_rule3.contains("create_agent"),
        "supervisor rule 3 must cover dispatch_to_agent, call_skill, and create_agent (inline prompt): {sup_rule3}"
    );
    assert!(
        sup_rule3.contains("calling `dispatch_to_agent` or `call_skill` again")
            || sup_rule3.contains("calling `dispatch_to_agent` (or `call_skill`)"),
        "supervisor rule 3 must instruct following up with dispatch_to_agent or call_skill after needs_clarification: {sup_rule3}"
    );

    // build_session_config reads mode from SQLite settings; build_session_config_with_mode overrides.
    let store = Store::open_in_memory().unwrap();
    let mut cfg = AppConfig::defaults(PathBuf::from("/tmp/hs.db"), PathBuf::from("/tmp/hs.sock"));
    cfg.prompt_clarification_mode = PromptClarificationMode::Supervisor;
    store.save_settings(&cfg).unwrap();

    let from_store = build_session_config(&profile, &store, vec![], false);
    assert_eq!(from_store.instructions, sup);

    let overridden = build_session_config_with_mode(
        &profile,
        &store,
        vec![],
        false,
        PromptClarificationMode::Live,
    );
    assert_eq!(overridden.instructions, live);
}

#[test]
fn active_agents_include_cli_model_and_effort_when_present() {
    let mut with_meta = sample_agent("a1", "Riri", AgentStatus::Running, None);
    with_meta.cli = AgentCli::Agy;
    with_meta.model = Some("Orchestrator (Neon/Helium)".into());
    with_meta.effort = Some("planner=medium, executor=low".into());

    let without_meta = sample_agent("a2", "Fifi", AgentStatus::Idle, None);

    let ctx = PromptContext {
        agents: vec![with_meta, without_meta],
        focused_agent_id: Some("a1".into()),
        ..Default::default()
    };
    let out = UltraBriefBilingualProfile.build_instructions(&ctx);

    assert!(out.contains("cli=agy"), "{out}");
    assert!(out.contains("model=Orchestrator (Neon/Helium)"), "{out}");
    assert!(out.contains("effort=planner=medium, executor=low"), "{out}");
    assert!(out.contains("cli=omp, status=idle, repo=/tmp/repo"), "{out}");
    assert!(out.contains("14. Model & Effort (Thinking Level):"), "{out}");
}
