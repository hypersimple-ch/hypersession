use std::io::Write;
use std::path::Path;

use hypersession_terminal::{
    TranscriptRole, lookup_agy_conversation_title, omp_cwd_slug, read_agy_transcript_tail,
    read_omp_transcript_tail, resolve_omp_transcript_path,
};
use rusqlite::Connection;

#[test]
fn agy_parser_extracts_user_planner_ask_question_variants_and_generic_answers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("transcript.jsonl");
    let lines = [
        r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","created_at":"2026-12-15T18:09:48Z","content":"<USER_REQUEST>\nClean untracked files\n</USER_REQUEST>\n<ADDITIONAL_METADATA>ignored</ADDITIONAL_METADATA>"}"#,
        r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-15T18:09:50Z","content":"Checking status before cleaning.","tool_calls":[{"name":"ask_question","args":{"questions":"[{\"is_multi_select\":false,\"options\":[\"(Recommended) Yes\",\"No\"],\"question\":\"Delete untracked files?\"}]"}}]}"#,
        r#"{"step_index":2,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-12-15T18:09:54Z","content":"Created At: 2026-12-15T18:09:54Z\nCompleted At: 2026-12-15T18:10:00Z\nDuration: 6s\nA1: (Recommended) Yes"}"#,
        r#"{"step_index":3,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-15T18:10:02Z","tool_calls":[{"name":"ask_question","args":{"questions":[{"is_multi_select":true,"options":["alpha","beta"],"question":"Which targets?"}]}}]}"#,
        r#"{"step_index":4,"source":"SYSTEM","type":"SYSTEM_MESSAGE","status":"DONE","created_at":"2026-12-15T18:10:03Z","content":"<SYSTEM_MESSAGE>ignored</SYSTEM_MESSAGE>"}"#,
        r#"{"step_index":5,"source":"MODEL","type":"GENERIC","status":"DONE","created_at":"2026-12-15T18:10:04Z","content":"Command exited with code 0.\n\nCommand output:\nhello"}"#,
    ];
    std::fs::write(&path, lines.join("\n")).unwrap();

    let entries = read_agy_transcript_tail(&path, 20).unwrap();
    assert_eq!(entries.len(), 5);

    assert_eq!(entries[0].role, TranscriptRole::User);
    assert_eq!(entries[0].text, "Clean untracked files");

    assert_eq!(entries[1].role, TranscriptRole::Assistant);
    assert_eq!(entries[1].text, "Checking status before cleaning.");

    assert_eq!(entries[2].role, TranscriptRole::ToolCall);
    assert_eq!(entries[2].tool_name.as_deref(), Some("ask_question"));
    let q1 = entries[2].question.as_ref().unwrap();
    assert_eq!(q1.question, "Delete untracked files?");
    assert!(!q1.multi_select);
    assert_eq!(q1.options.len(), 2);
    assert_eq!(q1.options[0].label, "(Recommended) Yes");

    assert_eq!(entries[3].role, TranscriptRole::ToolResult);
    assert_eq!(entries[3].tool_name.as_deref(), Some("ask_question"));
    assert_eq!(entries[3].text, "A1: (Recommended) Yes");

    assert_eq!(entries[4].role, TranscriptRole::ToolCall);
    let q2 = entries[4].question.as_ref().unwrap();
    assert_eq!(q2.question, "Which targets?");
    assert!(q2.multi_select);
    assert_eq!(q2.options.len(), 2);
    assert_eq!(q2.options[1].label, "beta");
}

#[test]
fn agy_tail_reader_seeks_multi_mb_transcript_without_reading_head() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("huge.jsonl");
    {
        let mut f = std::fs::File::create(&path).unwrap();
        // Write >5MB of filler records at the start so a tail seek skips them.
        let filler = r#"{"step_index":0,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","content":"<USER_REQUEST>old-entry-padding-"#.to_string()
            + &"x".repeat(400)
            + r#"</USER_REQUEST>"}"#;
        for _ in 0..12_000 {
            writeln!(f, "{filler}").unwrap();
        }
        writeln!(
            f,
            r#"{{"step_index":99999,"source":"USER_EXPLICIT","type":"USER_INPUT","status":"DONE","content":"<USER_REQUEST>latest user ask</USER_REQUEST>"}}"#
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"step_index":100000,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","content":"latest reply"}}"#
        )
        .unwrap();
    }

    assert!(std::fs::metadata(&path).unwrap().len() > 4 * 1024 * 1024);

    let entries = read_agy_transcript_tail(&path, 2).unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].role, TranscriptRole::User);
    assert_eq!(entries[0].text, "latest user ask");
    assert_eq!(entries[1].role, TranscriptRole::Assistant);
    assert_eq!(entries[1].text, "latest reply");
}

#[test]
fn agy_conversation_title_lookup_reads_sqlite_readonly() {
    let dir = tempfile::tempdir().unwrap();
    let db_path = dir.path().join("conversation_summaries.db");
    let conn = Connection::open(&db_path).unwrap();
    conn.execute_batch(
        r#"
        CREATE TABLE conversation_summaries (
            conversation_id TEXT PRIMARY KEY,
            title TEXT NOT NULL DEFAULT ''
        );
        INSERT INTO conversation_summaries (conversation_id, title)
            VALUES ('conv-123', 'Apply fluid effect to Kitty terminal');
        INSERT INTO conversation_summaries (conversation_id, title)
            VALUES ('conv-empty', '   ');
        "#,
    )
    .unwrap();
    drop(conn);

    assert_eq!(
        lookup_agy_conversation_title(&db_path, "conv-123").as_deref(),
        Some("Apply fluid effect to Kitty terminal")
    );
    assert_eq!(lookup_agy_conversation_title(&db_path, "conv-empty"), None);
    assert_eq!(lookup_agy_conversation_title(&db_path, "missing"), None);
    assert_eq!(
        lookup_agy_conversation_title(&dir.path().join("no-such.db"), "conv-123"),
        None
    );
}

#[test]
fn omp_v3_slug_header_fallback_and_message_parsing() {
    assert_eq!(
        omp_cwd_slug(
            Path::new("/home/daap/Codes/hypersession/hypersession-1"),
            Some(Path::new("/home/daap"))
        ),
        "-Codes-hypersession-hypersession-1"
    );
    assert_eq!(omp_cwd_slug(Path::new("/tmp"), Some(Path::new("/home/daap"))), "-tmp");
    assert_eq!(omp_cwd_slug(Path::new("/"), Some(Path::new("/home/daap"))), "-");

    let dir = tempfile::tempdir().unwrap();
    let sessions_dir = dir.path().join("sessions");
    let wrong_slug_dir = sessions_dir.join("-unrelated-slug");
    std::fs::create_dir_all(&wrong_slug_dir).unwrap();

    let target_cwd = Path::new("/home/test/project/app");
    let transcript = wrong_slug_dir.join("2026-12-24_abc123.jsonl");
    let lines = [
        r#"{"type":"title","v":1,"title":"Build feature","updatedAt":"2026-12-24T00:00:00Z","pad":"   "}"#,
        r#"{"type":"session","version":3,"id":"abc123-full","timestamp":"2026-12-24T00:00:00Z","cwd":"/home/test/project/app"}"#,
        r#"{"type":"message","timestamp":"2026-12-24T00:00:01Z","message":{"role":"user","content":[{"type":"text","text":"Implement auth"}]}}"#,
        r#"{"type":"message","timestamp":"2026-12-24T00:00:02Z","message":{"role":"assistant","content":[{"type":"thinking","thinking":"hmm"},{"type":"text","text":"Checking repo"},{"type":"toolCall","id":"call_1","name":"ask","arguments":{"html":"<form><p>Use JWT?</p><button>Yes</button></form>"}}]}}"#,
        r#"{"type":"message","timestamp":"2026-12-24T00:00:03Z","message":{"role":"toolResult","toolCallId":"call_1","toolName":"ask","content":[{"type":"text","text":"Yes"}]}}"#,
    ];
    std::fs::write(&transcript, lines.join("\n")).unwrap();

    // Header fallback finds the session even though slug directory name does not match.
    let resolved = resolve_omp_transcript_path(
        &sessions_dir,
        target_cwd,
        Some("abc123"),
        Some(Path::new("/home/test")),
    )
    .unwrap();
    assert_eq!(resolved, transcript);

    let entries = read_omp_transcript_tail(&resolved, 10).unwrap();
    assert_eq!(entries.len(), 4);
    assert_eq!(entries[0].role, TranscriptRole::User);
    assert_eq!(entries[0].text, "Implement auth");
    assert_eq!(entries[1].role, TranscriptRole::Assistant);
    assert_eq!(entries[1].text, "Checking repo");
    assert_eq!(entries[2].role, TranscriptRole::ToolCall);
    assert_eq!(entries[2].tool_name.as_deref(), Some("ask"));
    assert_eq!(entries[2].text, "Use JWT? Yes");
    assert!(
        entries[2]
            .question
            .as_ref()
            .unwrap()
            .raw_html
            .as_deref()
            .unwrap()
            .contains("<form>")
    );
    assert_eq!(entries[3].role, TranscriptRole::ToolResult);
    assert_eq!(entries[3].tool_name.as_deref(), Some("ask"));
    assert_eq!(entries[3].text, "Yes");
}

#[test]
fn parses_multi_question_agy_and_modern_omp_ask_transcripts() {
    let dir = tempfile::tempdir().unwrap();

    // agy multi-question ask_question
    let agy_path = dir.path().join("agy-multi.jsonl");
    let agy_line = r#"{"step_index":1,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-12-25T10:00:00Z","tool_calls":[{"name":"ask_question","args":{"questions":[{"question":"First?","is_multi_select":false,"options":["A","B"]},{"question":"Second?","is_multi_select":true,"options":["X","Y","Z"]}]}}]}"#;
    std::fs::write(&agy_path, agy_line).unwrap();
    let agy_entries = read_agy_transcript_tail(&agy_path, 5).unwrap();
    let pq = agy_entries[0].question.as_ref().unwrap();
    assert_eq!(pq.questions.len(), 2);
    assert_eq!(pq.questions[0].question, "First?");
    assert_eq!(pq.questions[1].question, "Second?");
    assert!(pq.questions[1].multi_select);
    assert!(agy_entries[0].text.contains("Q1/2"));
    assert!(agy_entries[0].text.contains("Q2/2"));

    // omp modern ask with arguments.questions
    let omp_path = dir.path().join("omp-multi.jsonl");
    let omp_line = r#"{"type":"message","timestamp":"2026-12-25T10:00:00Z","message":{"role":"assistant","content":[{"type":"toolCall","id":"call_m","name":"ask","arguments":{"questions":[{"id":"scope","header":"Scope","question":"Where to run?","multi":false,"recommended":0,"options":[{"label":"Every worktree"},{"label":"Primary only"}]},{"id":"commit","header":"Commit","question":"Commit locally?","multi":false,"options":[{"label":"Yes"},{"label":"No"}]}]}}]}}"#;
    std::fs::write(&omp_path, omp_line).unwrap();
    let omp_entries = read_omp_transcript_tail(&omp_path, 5).unwrap();
    let opq = omp_entries[0].question.as_ref().unwrap();
    assert_eq!(opq.questions.len(), 2);
    assert_eq!(opq.questions[0].header.as_deref(), Some("Scope"));
    assert_eq!(opq.questions[0].recommended, Some(0));
    assert_eq!(opq.questions[1].question, "Commit locally?");
    assert!(omp_entries[0].text.contains("Q1/2"));
    assert!(omp_entries[0].text.contains("Q2/2"));
}

#[test]
fn reads_omp_and_agy_model_and_effort() {
    use hypersession_terminal::{read_agy_settings_model_and_effort, read_omp_model_and_effort};

    let dir = tempfile::tempdir().unwrap();
    let omp_path = dir.path().join("session.jsonl");
    let lines = [
        r#"{"type":"session","version":3,"id":"s1","cwd":"/tmp/repo"}"#,
        r#"{"type":"model_change","model":"anthropic/claude-sonnet-5-5"}"#,
        r#"{"type":"thinking_level_change","thinkingLevel":"low"}"#,
        r#"{"type":"model_change","model":"anthropic/claude-opus-5-5"}"#,
        r#"{"type":"thinking_level_change","thinkingLevel":"HIGH"}"#,
    ]
    .join("\n");
    std::fs::write(&omp_path, lines).unwrap();
    assert_eq!(
        read_omp_model_and_effort(&omp_path),
        Some((
            Some("anthropic/claude-opus-5-5".to_string()),
            Some("high".to_string()),
        ))
    );

    let settings_path = dir.path().join("settings.json");
    std::fs::write(
        &settings_path,
        r#"{"model":"Orchestrator (Neon)","orchestrator":{"planner":"Gemini Neon (Medium)","executor":"Gemini Helium (Low)"}}"#,
    )
    .unwrap();
    assert_eq!(
        read_agy_settings_model_and_effort(&settings_path),
        Some((
            "Orchestrator (Neon)".to_string(),
            Some("planner=medium, executor=low".to_string()),
        ))
    );

    std::fs::write(&settings_path, r#"{"model":"Gemini Neon (High)"}"#).unwrap();
    assert_eq!(
        read_agy_settings_model_and_effort(&settings_path),
        Some(("Gemini Neon (High)".to_string(), Some("high".to_string())))
    );
}
