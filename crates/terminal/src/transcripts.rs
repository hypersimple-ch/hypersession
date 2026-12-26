use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use hypersession_core::{AgentCli, PendingQuestion};
pub use hypersession_core::{TranscriptEntry, TranscriptRole};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::Value;

pub const DEFAULT_TAIL_BYTES: usize = 256 * 1024;
const MAX_TAIL_BYTES: usize = 4 * 1024 * 1024;


/// Reads complete lines from the tail of a file by seeking near the end.
/// Never loads multi-megabyte files completely into memory.
pub fn read_tail_lines(path: &Path, max_bytes: usize) -> io::Result<Vec<String>> {
    let mut file = File::open(path)?;
    let len = file.metadata()?.len();
    let window = len.min(max_bytes as u64);
    let start = len.saturating_sub(window);
    file.seek(SeekFrom::Start(start))?;

    let mut buf = Vec::with_capacity(window as usize);
    file.read_to_end(&mut buf)?;

    let text = String::from_utf8_lossy(&buf);
    let mut lines: Vec<&str> = text.lines().collect();
    if start > 0 && !lines.is_empty() {
        // First slice may be mid-line after seeking into the file.
        lines.remove(0);
    }

    Ok(lines
        .into_iter()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .map(ToOwned::to_owned)
        .collect())
}

fn read_first_lines(path: &Path, max_lines: usize) -> io::Result<Vec<String>> {
    use std::io::BufRead;
    let file = File::open(path)?;
    let reader = io::BufReader::new(file);
    let mut out = Vec::with_capacity(max_lines);
    for line in reader.lines().take(max_lines) {
        out.push(line?);
    }
    Ok(out)
}

/// Reads the tail of a JSONL transcript with adaptive byte-window expansion
/// so multi-MB files stay bounded while still filling `max_turns` when possible.
fn read_parsed_tail(
    path: &Path,
    max_turns: usize,
    parse_line: impl Fn(&str) -> Vec<TranscriptEntry>,
) -> io::Result<Vec<TranscriptEntry>> {
    let limit = if max_turns == 0 { 15 } else { max_turns };
    let file_len = std::fs::metadata(path)?.len();
    let mut window = DEFAULT_TAIL_BYTES;
    let entries = loop {
        let lines = read_tail_lines(path, window)?;
        let mut parsed = Vec::new();
        for line in &lines {
            parsed.extend(parse_line(line));
        }
        if parsed.len() >= limit || window as u64 >= file_len || window >= MAX_TAIL_BYTES {
            break parsed;
        }
        window = (window * 2).min(MAX_TAIL_BYTES);
    };

    let start = entries.len().saturating_sub(limit);
    Ok(entries.into_iter().skip(start).collect())
}

/// Reads recent turns from an `agy` or `omp` JSONL transcript tail.
pub fn read_transcript_tail(
    cli: AgentCli,
    path: &Path,
    max_turns: usize,
) -> io::Result<Vec<TranscriptEntry>> {
    match cli {
        AgentCli::Agy => read_agy_transcript_tail(path, max_turns),
        AgentCli::Omp => read_omp_transcript_tail(path, max_turns),
    }
}

/// Reads recent entries from an `agy` `transcript.jsonl` tail.
pub fn read_agy_transcript_tail(path: &Path, max_turns: usize) -> io::Result<Vec<TranscriptEntry>> {
    read_parsed_tail(path, max_turns, parse_agy_transcript_line)
}

/// Reads recent entries from an `omp` v3 session JSONL tail.
pub fn read_omp_transcript_tail(path: &Path, max_turns: usize) -> io::Result<Vec<TranscriptEntry>> {
    read_parsed_tail(path, max_turns, parse_omp_transcript_line)
}

pub fn parse_agy_transcript_line(line: &str) -> Vec<TranscriptEntry> {
    let Ok(val) = serde_json::from_str::<Value>(line) else {
        return Vec::new();
    };
    let entry_type = val.get("type").and_then(Value::as_str).unwrap_or("");
    let timestamp = val
        .get("created_at")
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);

    match entry_type {
        "USER_INPUT" => {
            let raw = val.get("content").and_then(Value::as_str).unwrap_or("");
            let text = extract_xml_tag(raw, "USER_REQUEST")
                .unwrap_or(raw)
                .trim()
                .to_string();
            if text.is_empty() {
                Vec::new()
            } else {
                vec![TranscriptEntry {
                    role: TranscriptRole::User,
                    text,
                    tool_name: None,
                    timestamp,
                    question: None,
                }]
            }
        }
        "PLANNER_RESPONSE" => {
            let mut out = Vec::new();
            if let Some(content) = val
                .get("content")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                out.push(TranscriptEntry {
                    role: TranscriptRole::Assistant,
                    text: content.to_string(),
                    tool_name: None,
                    timestamp: timestamp.clone(),
                    question: None,
                });
            }
            if let Some(calls) = val.get("tool_calls").and_then(Value::as_array) {
                for call in calls {
                    let name = call.get("name").and_then(Value::as_str).unwrap_or("");
                    if name == "ask_question" {
                        let args = call.get("args").unwrap_or(&Value::Null);
                        let question = parse_agy_ask_question(args, timestamp.as_deref());
                        let text = question
                            .as_ref()
                            .map(format_question_summary)
                            .unwrap_or_else(|| "ask_question".to_string());
                        out.push(TranscriptEntry {
                            role: TranscriptRole::ToolCall,
                            text,
                            tool_name: Some("ask_question".to_string()),
                            timestamp: timestamp.clone(),
                            question,
                        });
                    }
                }
            }
            out
        }
        "GENERIC" => {
            let raw = val.get("content").and_then(Value::as_str).unwrap_or("");
            if let Some(answer) = extract_agy_recorded_answer(raw) {
                vec![TranscriptEntry {
                    role: TranscriptRole::ToolResult,
                    text: answer,
                    tool_name: Some("ask_question".to_string()),
                    timestamp,
                    question: None,
                }]
            } else {
                Vec::new()
            }
        }
        _ => Vec::new(),
    }
}

fn extract_xml_tag<'a>(input: &'a str, tag: &str) -> Option<&'a str> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = input.find(&open)? + open.len();
    let rest = &input[start..];
    let end = rest.find(&close)?;
    Some(rest[..end].trim())
}

pub(crate) fn extract_agy_recorded_answer(content: &str) -> Option<String> {
    let mut answers = Vec::new();
    for line in content.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix('A')
            && let Some((idx, val)) = rest.split_once(':')
            && !idx.is_empty()
            && idx.bytes().all(|b| b.is_ascii_digit())
        {
            answers.push(format!("A{idx}: {}", val.trim()));
        }
    }
    if answers.is_empty() {
        None
    } else {
        Some(answers.join("\n"))
    }
}

fn parse_agy_ask_question(args: &Value, timestamp: Option<&str>) -> Option<PendingQuestion> {
    let req_id = args
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("ask_question");
    if args.get("questions").is_none() {
        return None;
    }
    let mut pq = crate::hook::parse_ask_question_payload(Some(args), Some(req_id));
    if pq.questions.is_empty() {
        return None;
    }
    pq.created_at = timestamp.unwrap_or_default().to_string();
    Some(pq)
}

fn format_question_summary(q: &PendingQuestion) -> String {
    if q.is_multi_question() {
        return q.format_remaining_for_context();
    }
    if q.options.is_empty() {
        return q.question.clone();
    }
    let opts: Vec<String> = q
        .options
        .iter()
        .map(|o| format!("[{}] {}", o.id, o.label))
        .collect();
    format!("{} ({})", q.question, opts.join(" | "))
}

/// Looks up an `agy` conversation title from `conversation_summaries.db` in read-only mode.
pub fn lookup_agy_conversation_title(db_path: &Path, conversation_id: &str) -> Option<String> {
    if !db_path.exists() {
        return None;
    }
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    let title: Option<String> = conn
        .query_row(
            "SELECT title FROM conversation_summaries WHERE conversation_id = ?1 LIMIT 1",
            [conversation_id],
            |row| row.get(0),
        )
        .optional()
        .ok()?;
    title.map(|t| t.trim().to_string()).filter(|t| !t.is_empty())
}

/// Default path for `agy`'s `conversation_summaries.db`.
pub fn default_agy_summaries_db_path() -> Option<PathBuf> {
    dirs::home_dir().map(|h| {
        h.join(".gemini")
            .join("antigravity-cli")
            .join("conversation_summaries.db")
    })
}

/// Default path for an `agy` conversation's `transcript.jsonl`.
pub fn default_agy_transcript_path(conversation_id: &str) -> Option<PathBuf> {
    dirs::home_dir().map(|h| {
        h.join(".gemini")
            .join("antigravity-cli")
            .join("brain")
            .join(conversation_id)
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl")
    })
}

pub fn parse_omp_transcript_line(line: &str) -> Vec<TranscriptEntry> {
    let Ok(val) = serde_json::from_str::<Value>(line) else {
        return Vec::new();
    };
    if val.get("type").and_then(Value::as_str) != Some("message") {
        return Vec::new();
    }
    let Some(msg) = val.get("message") else {
        return Vec::new();
    };
    let role = msg.get("role").and_then(Value::as_str).unwrap_or("");
    let timestamp = val
        .get("timestamp")
        .or_else(|| msg.get("timestamp"))
        .and_then(Value::as_str)
        .map(ToOwned::to_owned);

    match role {
        "user" => {
            let text = extract_omp_content_text(msg.get("content"));
            if text.is_empty() {
                Vec::new()
            } else {
                vec![TranscriptEntry {
                    role: TranscriptRole::User,
                    text,
                    tool_name: None,
                    timestamp,
                    question: None,
                }]
            }
        }
        "assistant" => {
            let mut out = Vec::new();
            if let Some(items) = msg.get("content").and_then(Value::as_array) {
                for item in items {
                    match item.get("type").and_then(Value::as_str).unwrap_or("") {
                        "text" => {
                            if let Some(text) = item
                                .get("text")
                                .and_then(Value::as_str)
                                .map(str::trim)
                                .filter(|s| !s.is_empty())
                            {
                                out.push(TranscriptEntry {
                                    role: TranscriptRole::Assistant,
                                    text: text.to_string(),
                                    tool_name: None,
                                    timestamp: timestamp.clone(),
                                    question: None,
                                });
                            }
                        }
                        "toolCall" => {
                            let name = item.get("name").and_then(Value::as_str).unwrap_or("");
                            if name == "ask" {
                                let args = item.get("arguments").unwrap_or(&Value::Null);
                                let raw_html = args
                                    .get("html")
                                    .and_then(Value::as_str)
                                    .map(ToOwned::to_owned);
                                let request_id = item
                                    .get("id")
                                    .and_then(Value::as_str)
                                    .unwrap_or("ask")
                                    .to_string();
                                let structured = if args.get("questions").is_some() {
                                    let mut pq = crate::hook::parse_ask_question_payload(
                                        Some(args),
                                        Some(&request_id),
                                    );
                                    if pq.questions.is_empty() {
                                        None
                                    } else {
                                        pq.raw_html = raw_html.clone();
                                        pq.created_at = timestamp.clone().unwrap_or_default();
                                        Some(pq)
                                    }
                                } else {
                                    None
                                };
                                if let Some(pq) = structured {
                                    let text = format_question_summary(&pq);
                                    out.push(TranscriptEntry {
                                        role: TranscriptRole::ToolCall,
                                        text,
                                        tool_name: Some("ask".to_string()),
                                        timestamp: timestamp.clone(),
                                        question: Some(pq),
                                    });
                                } else {
                                    let text = raw_html
                                        .as_deref()
                                        .map(strip_html_tags)
                                        .filter(|s| !s.is_empty())
                                        .or_else(|| {
                                            args.get("question")
                                                .and_then(Value::as_str)
                                                .map(ToOwned::to_owned)
                                        })
                                        .unwrap_or_else(|| "ask".to_string());
                                    out.push(TranscriptEntry {
                                        role: TranscriptRole::ToolCall,
                                        text: text.clone(),
                                        tool_name: Some("ask".to_string()),
                                        timestamp: timestamp.clone(),
                                        question: Some(PendingQuestion {
                                            request_id,
                                            question: text,
                                            options: Vec::new(),
                                            multi_select: false,
                                            questions: Vec::new(),
                                            current_index: 0,
                                            answered: Vec::new(),
                                            raw_html,
                                            created_at: timestamp.clone().unwrap_or_default(),
                                        }),
                                    });
                                }
                            }
                        }
                        _ => {}
                    }
                }
            } else if let Some(text) = msg
                .get("content")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                out.push(TranscriptEntry {
                    role: TranscriptRole::Assistant,
                    text: text.to_string(),
                    tool_name: None,
                    timestamp,
                    question: None,
                });
            }
            out
        }
        "toolResult" => {
            let tool_name = msg
                .get("toolName")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned);
            let text = extract_omp_content_text(msg.get("content"));
            if text.is_empty() {
                Vec::new()
            } else {
                vec![TranscriptEntry {
                    role: TranscriptRole::ToolResult,
                    text,
                    tool_name,
                    timestamp,
                    question: None,
                }]
            }
        }
        _ => Vec::new(),
    }
}

fn extract_omp_content_text(content: Option<&Value>) -> String {
    let Some(content) = content else {
        return String::new();
    };
    match content {
        Value::String(s) => s.trim().to_string(),
        Value::Array(items) => items
            .iter()
            .filter_map(|item| {
                if item.get("type").and_then(Value::as_str) == Some("text") {
                    item.get("text")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                } else {
                    None
                }
            })
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

fn strip_html_tags(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut in_tag = false;
    for ch in input.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => {
                in_tag = false;
                if !out.ends_with(' ') && !out.is_empty() {
                    out.push(' ');
                }
            }
            _ if !in_tag => out.push(ch),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Computes `omp`'s session directory slug for a working directory.
/// Matches observed host format: strip `home_dir` prefix (or leading `/`),
/// replace `/` and spaces with `-`, prefix with `-`.
pub fn omp_cwd_slug(cwd: &Path, home_dir: Option<&Path>) -> String {
    let stripped = match home_dir {
        Some(home) => cwd
            .strip_prefix(home)
            .ok()
            .or_else(|| cwd.strip_prefix("/").ok()),
        None => cwd.strip_prefix("/").ok(),
    };
    let rel = stripped
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| cwd.to_string_lossy().into_owned());
    let trimmed = rel.trim_matches('/');
    if trimmed.is_empty() {
        return "-".to_string();
    }
    let normalized: String = trimmed
        .chars()
        .map(|c| {
            if c == '/' || c.is_whitespace() {
                '-'
            } else {
                c
            }
        })
        .collect();
    format!("-{normalized}")
}

/// Default base directory for `omp` v3 session JSONL transcripts.
pub fn default_omp_sessions_dir() -> Option<PathBuf> {
    dirs::home_dir().map(|h| h.join(".omp").join("agent").join("sessions"))
}

/// Resolves the newest `omp` v3 session JSONL transcript matching `cwd` (and optional `session_id`).
/// Checks the computed slug directory first, then falls back to scanning session headers (`version: 3`, `cwd`).
pub fn resolve_omp_transcript_path(
    sessions_dir: &Path,
    cwd: &Path,
    session_id: Option<&str>,
    home_dir: Option<&Path>,
) -> Option<PathBuf> {
    if !sessions_dir.is_dir() {
        return None;
    }

    let slug = omp_cwd_slug(cwd, home_dir);
    let slug_dir = sessions_dir.join(slug);
    if slug_dir.is_dir()
        && let Some(found) = newest_matching_omp_jsonl(&slug_dir, cwd, session_id, true)
    {
        return Some(found);
    }

    // Header fallback across all slug subdirectories.
    let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
    let Ok(entries) = std::fs::read_dir(sessions_dir) else {
        return None;
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        if !dir.is_dir() || dir == slug_dir {
            continue;
        }
        if let Some(candidate) = newest_matching_omp_jsonl(&dir, cwd, session_id, false) {
            let mtime = std::fs::metadata(&candidate)
                .and_then(|m| m.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            if best.as_ref().is_none_or(|(t, _)| mtime > *t) {
                best = Some((mtime, candidate));
            }
        }
    }
    best.map(|(_, path)| path)
}

fn newest_matching_omp_jsonl(
    dir: &Path,
    target_cwd: &Path,
    session_id: Option<&str>,
    allow_without_header_cwd_match: bool,
) -> Option<PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return None;
    };
    let mut candidates: Vec<(std::time::SystemTime, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() || path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        let Some(header) = read_omp_session_header(&path) else {
            if allow_without_header_cwd_match && session_id.is_none() {
                let mtime = std::fs::metadata(&path)
                    .and_then(|m| m.modified())
                    .unwrap_or(std::time::UNIX_EPOCH);
                candidates.push((mtime, path));
            }
            continue;
        };
        if header.version != 3 {
            continue;
        }
        if let Some(sid) = session_id {
            let matches_id = header
                .id
                .as_deref()
                .is_some_and(|id| id == sid || id.starts_with(sid));
            let matches_filename = path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.contains(sid));
            if !matches_id && !matches_filename {
                continue;
            }
        }
        if header.cwd.as_deref() == Some(target_cwd) {
            let mtime = std::fs::metadata(&path)
                .and_then(|m| m.modified())
                .unwrap_or(std::time::UNIX_EPOCH);
            candidates.push((mtime, path));
        }
    }
    candidates.sort_by(|a, b| b.0.cmp(&a.0));
    candidates.into_iter().next().map(|(_, path)| path)
}

struct OmpSessionHeader {
    version: u64,
    id: Option<String>,
    cwd: Option<PathBuf>,
}

fn read_omp_session_header(path: &Path) -> Option<OmpSessionHeader> {
    let lines = read_first_lines(path, 5).ok()?;
    for line in lines {
        let Ok(val) = serde_json::from_str::<Value>(&line) else {
            continue;
        };
        if val.get("type").and_then(Value::as_str) == Some("session") {
            let version = val.get("version").and_then(Value::as_u64)?;
            let id = val.get("id").and_then(Value::as_str).map(ToOwned::to_owned);
            let cwd = val.get("cwd").and_then(Value::as_str).map(PathBuf::from);
            return Some(OmpSessionHeader { version, id, cwd });
        }
    }
    None
}

/// Extracts the latest `model_change` (`model`) and `thinking_level_change` (`thinkingLevel`)
/// from the tail of an `omp` session JSONL file.
pub fn read_omp_model_and_effort(path: &Path) -> Option<(Option<String>, Option<String>)> {
    let lines = read_tail_lines(path, DEFAULT_TAIL_BYTES).ok()?;
    let mut model = None;
    let mut effort = None;
    for line in lines.iter().rev() {
        let Ok(val) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        match val.get("type").and_then(Value::as_str) {
            Some("model_change") if model.is_none() => {
                model = val
                    .get("model")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
            }
            Some("thinking_level_change") if effort.is_none() => {
                effort = val
                    .get("thinkingLevel")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_ascii_lowercase());
            }
            _ => {}
        }
        if model.is_some() && effort.is_some() {
            break;
        }
    }
    if model.is_none() && effort.is_none() {
        None
    } else {
        Some((model, effort))
    }
}

/// Reads the configured model and effort/thinking level from AGY's `settings.json`.
pub fn read_agy_settings_model_and_effort(settings_path: &Path) -> Option<(String, Option<String>)> {
    let raw = std::fs::read_to_string(settings_path).ok()?;
    let val: Value = serde_json::from_str(&raw).ok()?;
    let model = val
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())?
        .to_string();

    let effort = if model.to_ascii_lowercase().contains("orchestrator") {
        let orch = val.get("orchestrator");
        let planner_effort = orch
            .and_then(|o| o.get("planner"))
            .and_then(Value::as_str)
            .and_then(crate::adapters::infer_effort_from_model_name);
        let executor_effort = orch
            .and_then(|o| o.get("executor"))
            .and_then(Value::as_str)
            .and_then(crate::adapters::infer_effort_from_model_name);
        match (planner_effort, executor_effort) {
            (Some(p), Some(e)) => Some(format!("planner={p}, executor={e}")),
            (Some(p), None) => Some(format!("planner={p}")),
            (None, Some(e)) => Some(format!("executor={e}")),
            (None, None) => None,
        }
    } else {
        crate::adapters::infer_effort_from_model_name(&model)
    };

    Some((model, effort))
}
