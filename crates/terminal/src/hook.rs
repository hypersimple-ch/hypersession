use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::io::AsRawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use chrono::Utc;
use hypersession_core::{
    AgentCli, AgentEvent, CtlRequest, PendingQuestion, QuestionItem, QuestionOption,
    default_socket_path,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::kitty::parse_kitty_ls_json;
use crate::proc::read_proc_stat_from;

const DEFAULT_SOCKET_TIMEOUT: Duration = Duration::from_millis(200);
const DEFAULT_KITTY_TIMEOUT: Duration = Duration::from_millis(300);
const MAX_PPID_HOPS: usize = 16;

#[derive(Debug, Clone)]
pub struct HookEnv {
    pub agents_dir: PathBuf,
    pub daemon_socket: PathBuf,
    pub proc_root: PathBuf,
    pub kitty_socket: Option<String>,
    pub kitty_window_id: Option<u64>,
    pub kitty_bin: PathBuf,
    pub start_pid: u32,
    pub socket_timeout: Duration,
    pub kitty_timeout: Duration,
    pub agy_summaries_db_path: Option<PathBuf>,
}

impl HookEnv {
    pub fn from_process() -> Self {
        let state_base = std::env::var("XDG_STATE_HOME")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .or_else(|| dirs::home_dir().map(|h| h.join(".local").join("state")))
            .unwrap_or_else(|| PathBuf::from("/tmp"));

        let daemon_socket = std::env::var("HYPERSESSION_SOCKET")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                let xdg = std::env::var("XDG_RUNTIME_DIR").ok();
                default_socket_path(xdg.as_deref())
            });

        let kitty_socket = std::env::var("KITTY_LISTEN_ON")
            .ok()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let kitty_window_id = std::env::var("KITTY_WINDOW_ID")
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .filter(|&id| id > 0);

        Self {
            agents_dir: state_base.join("hypersession").join("agents"),
            daemon_socket,
            proc_root: PathBuf::from("/proc"),
            kitty_socket,
            kitty_window_id,
            kitty_bin: PathBuf::from("kitty"),
            start_pid: std::process::id(),
            socket_timeout: DEFAULT_SOCKET_TIMEOUT,
            kitty_timeout: DEFAULT_KITTY_TIMEOUT,
            agy_summaries_db_path: crate::transcripts::default_agy_summaries_db_path(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LockedAgentDescriptor {
    pub cli: AgentCli,
    pub pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub proc_start_time: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript_path: Option<PathBuf>,
    pub cwd: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kitty_socket: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kitty_window_id: Option<u64>,
    #[serde(default)]
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ipc_socket: Option<PathBuf>,
    #[serde(default)]
    pub updated_at: String,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct AgyHookToolCall {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    args: Option<Value>,
}

#[derive(Debug, Clone, Default, Deserialize)]
struct AgyHookPayload {
    #[serde(default, rename = "hookEventName")]
    hook_event_name: Option<String>,
    #[serde(default, rename = "conversationId")]
    conversation_id: Option<String>,
    #[serde(default)]
    cwd: Option<String>,
    #[serde(default, rename = "transcriptPath")]
    transcript_path: Option<String>,
    #[serde(default, rename = "toolCall")]
    tool_call: Option<AgyHookToolCall>,
    #[serde(default, rename = "tool_call")]
    tool_call_snake: Option<AgyHookToolCall>,
    #[serde(default, rename = "tool_name")]
    tool_name: Option<String>,
    #[serde(default, rename = "toolName")]
    tool_name_camel: Option<String>,
    #[serde(default, rename = "tool_input")]
    tool_input: Option<Value>,
    #[serde(default, rename = "toolInput")]
    tool_input_camel: Option<Value>,
    #[serde(default, rename = "tool_response")]
    tool_response: Option<Value>,
    #[serde(default, rename = "toolResponse")]
    tool_response_camel: Option<Value>,
    #[serde(default, rename = "tool_result")]
    tool_result: Option<Value>,
    #[serde(default, rename = "toolResult")]
    tool_result_camel: Option<Value>,
    #[serde(default)]
    result: Option<Value>,
    #[serde(default)]
    output: Option<Value>,
    #[serde(default, rename = "tool_use_id")]
    tool_use_id: Option<String>,
    #[serde(default, rename = "toolUseId")]
    tool_use_id_camel: Option<String>,
    #[serde(default, rename = "terminationReason")]
    termination_reason: Option<String>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default, rename = "fullyIdle")]
    fully_idle: Option<bool>,
    #[serde(default, rename = "invocationNum")]
    invocation_num: Option<u64>,
}

impl AgyHookPayload {
    fn event_name(&self) -> &str {
        self.hook_event_name.as_deref().unwrap_or("")
    }

    fn tool_call(&self) -> Option<&AgyHookToolCall> {
        self.tool_call.as_ref().or(self.tool_call_snake.as_ref())
    }

    fn tool_name(&self) -> Option<&str> {
        self.tool_call()
            .and_then(|tc| tc.name.as_deref())
            .or(self.tool_name.as_deref())
            .or(self.tool_name_camel.as_deref())
    }

    fn tool_input(&self) -> Option<&Value> {
        self.tool_call()
            .and_then(|tc| tc.args.as_ref())
            .or(self.tool_input.as_ref())
            .or(self.tool_input_camel.as_ref())
    }

    fn tool_use_id(&self) -> Option<&str> {
        self.tool_call()
            .and_then(|tc| tc.id.as_deref())
            .or(self.tool_use_id.as_deref())
            .or(self.tool_use_id_camel.as_deref())
    }

    fn tool_output(&self) -> Option<&Value> {
        self.tool_response
            .as_ref()
            .or(self.tool_response_camel.as_ref())
            .or(self.tool_result.as_ref())
            .or(self.tool_result_camel.as_ref())
            .or(self.result.as_ref())
            .or(self.output.as_ref())
    }

    fn transcript_path(&self) -> Option<PathBuf> {
        self.transcript_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
    }
}

fn compact_answer_text(raw: &str) -> Option<String> {
    let collapsed = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.is_empty() {
        return None;
    }
    const MAX_ANSWER_CHARS: usize = 500;
    if collapsed.chars().count() <= MAX_ANSWER_CHARS {
        Some(collapsed)
    } else {
        let mut out: String = collapsed.chars().take(MAX_ANSWER_CHARS - 1).collect();
        out.push('…');
        Some(out)
    }
}

fn extract_answer_from_value(value: &Value) -> Option<String> {
    match value {
        Value::String(s) => {
            if let Some(parsed) = crate::transcripts::extract_agy_recorded_answer(s) {
                compact_answer_text(&parsed)
            } else {
                compact_answer_text(s)
            }
        }
        Value::Object(map) => {
            for key in ["answer", "answers", "output", "content", "text"] {
                if let Some(val) = map.get(key)
                    && let Some(extracted) = extract_answer_from_value(val)
                {
                    return Some(extracted);
                }
            }
            None
        }
        Value::Array(items) => {
            let parts: Vec<String> = items
                .iter()
                .filter_map(extract_answer_from_value)
                .collect();
            if parts.is_empty() {
                None
            } else {
                compact_answer_text(&parts.join("; "))
            }
        }
        _ => None,
    }
}

fn extract_post_tool_use_answer(payload: &AgyHookPayload) -> Option<String> {
    payload.tool_output().and_then(extract_answer_from_value)
}

fn is_ask_question_tool(name: Option<&str>) -> bool {
    let Some(raw) = name.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    raw == "ask_question" || raw.ends_with(":ask_question")
}

/// Returns the stdout JSON string guaranteed by the `agy` hook contract.
pub fn agy_hook_stdout_json(event_name: &str) -> &'static str {
    if event_name == "PreToolUse" {
        "{\"decision\":\"allow\"}"
    } else {
        "{}"
    }
}

/// Walks `/proc/<pid>/stat` PPID chain (up to 16 hops) looking for enclosing `agy`.
/// Falls back to `(start_pid, stat.start_time)` when no `agy` ancestor exists (e.g. tests).
pub fn find_enclosing_agy_process(proc_root: &Path, start_pid: u32) -> (u32, Option<u64>) {
    let mut current = start_pid;
    let mut first_stat = None;
    for _ in 0..MAX_PPID_HOPS {
        let Some(stat) = read_proc_stat_from(proc_root, current) else {
            break;
        };
        if first_stat.is_none() {
            first_stat = Some(stat.clone());
        }
        if stat.comm == "agy" {
            return (stat.pid, Some(stat.start_time));
        }
        if stat.ppid == 0 || stat.ppid == current {
            break;
        }
        current = stat.ppid;
    }
    if let Some(stat) = first_stat {
        (stat.pid, Some(stat.start_time))
    } else {
        (start_pid, None)
    }
}

/// Parses `ask_question` / `ask` payloads where `questions` (or the root value) may be
/// either a raw JSON array or a JSON-encoded string containing an array. Captures all
/// questions in the payload.
pub fn parse_ask_question_payload(
    tool_input: Option<&Value>,
    request_id: Option<&str>,
) -> PendingQuestion {
    let req_id = request_id
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .unwrap_or_else(|| format!("agy-ask-{}", Utc::now().timestamp_millis()));
    let created_at = Utc::now().to_rfc3339();

    let owned_input: Value;
    let input = match tool_input {
        None => {
            return PendingQuestion {
                request_id: req_id,
                question: "User input requested".to_string(),
                options: Vec::new(),
                multi_select: false,
                questions: Vec::new(),
                current_index: 0,
                answered: Vec::new(),
                raw_html: None,
                created_at,
            };
        }
        Some(Value::String(s)) => match serde_json::from_str::<Value>(s.trim()) {
            Ok(parsed @ Value::Object(_)) => {
                owned_input = parsed;
                &owned_input
            }
            _ => tool_input.unwrap(),
        },
        Some(v) => v,
    };

    let questions_val = if let Some(q) = input.get("questions") {
        decode_json_array_or_string(q)
    } else if input.is_array() || input.is_string() {
        decode_json_array_or_string(input)
    } else {
        None
    };

    if let Some(Value::Array(items)) = questions_val {
        let parsed_questions: Vec<QuestionItem> = items
            .iter()
            .filter_map(|item| {
                let obj = item.as_object()?;
                let id = obj
                    .get("id")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                let header = obj
                    .get("header")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                let question = obj
                    .get("question")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("User input requested")
                    .to_string();
                let multi_select = obj
                    .get("is_multi_select")
                    .or_else(|| obj.get("multi_select"))
                    .or_else(|| obj.get("multiSelect"))
                    .or_else(|| obj.get("multi"))
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let options = obj
                    .get("options")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .enumerate()
                            .filter_map(|(idx, opt)| parse_question_option(idx, opt))
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                let recommended = obj
                    .get("recommended")
                    .and_then(Value::as_u64)
                    .and_then(|v| usize::try_from(v).ok())
                    .filter(|&idx| idx < options.len());

                Some(QuestionItem {
                    id,
                    header,
                    question,
                    options,
                    multi_select,
                    recommended,
                })
            })
            .collect();

        if let Some(first) = parsed_questions.first() {
            return PendingQuestion {
                request_id: req_id,
                question: first.question.clone(),
                options: first.options.clone(),
                multi_select: first.multi_select,
                questions: parsed_questions,
                current_index: 0,
                answered: Vec::new(),
                raw_html: None,
                created_at,
            };
        }
    }

    let fallback_q = input
        .get("question")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("User input requested")
        .to_string();

    PendingQuestion {
        request_id: req_id,
        question: fallback_q,
        options: Vec::new(),
        multi_select: false,
        questions: Vec::new(),
        current_index: 0,
        answered: Vec::new(),
        raw_html: None,
        created_at,
    }
}

fn decode_json_array_or_string(value: &Value) -> Option<Value> {
    match value {
        Value::Array(_) => Some(value.clone()),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return None;
            }
            serde_json::from_str::<Value>(trimmed)
                .ok()
                .filter(Value::is_array)
        }
        _ => None,
    }
}

fn parse_question_option(idx: usize, value: &Value) -> Option<QuestionOption> {
    match value {
        Value::String(s) => {
            let label = s.trim();
            if label.is_empty() {
                return None;
            }
            Some(QuestionOption {
                id: format!("opt_{}", idx + 1),
                label: label.to_string(),
                description: None,
                selected: false,
            })
        }
        Value::Object(map) => {
            let label = map
                .get("label")
                .or_else(|| map.get("text"))
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())?;
            let id = map
                .get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| format!("opt_{}", idx + 1));
            let description = map
                .get("description")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned);
            let selected = map
                .get("selected")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            Some(QuestionOption {
                id,
                label: label.to_string(),
                description,
                selected,
            })
        }
        _ => None,
    }
}

struct FlockGuard {
    file: File,
}

impl FlockGuard {
    fn lock_exclusive(lock_path: &Path) -> std::io::Result<Self> {
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(lock_path)?;
        let rc = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_EX) };
        if rc != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(Self { file })
    }
}

impl Drop for FlockGuard {
    fn drop(&mut self) {
        unsafe {
            libc::flock(self.file.as_raw_fd(), libc::LOCK_UN);
        }
    }
}

fn read_descriptor(path: &Path) -> Option<LockedAgentDescriptor> {
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn write_descriptor_atomic(path: &Path, desc: &LockedAgentDescriptor) -> std::io::Result<()> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(
        ".{}.{}.tmp",
        path.file_name().and_then(|n| n.to_str()).unwrap_or("desc"),
        std::process::id()
    ));
    let mut encoded = serde_json::to_vec_pretty(desc)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    encoded.push(b'\n');

    let mut file = File::create(&tmp)?;
    file.write_all(&encoded)?;
    file.sync_all()?;
    drop(file);
    fs::rename(&tmp, path)?;
    Ok(())
}

/// Checks Kitty focus for `(kitty_socket, kitty_window_id)` synchronously with a bounded timeout.
/// Enforces the 3-flag invariant (`os_window.is_focused && tab.is_focused && window.is_focused`).
pub fn query_kitty_window_focused_sync(
    kitty_bin: &Path,
    socket: &str,
    window_id: u64,
    timeout: Duration,
) -> Option<bool> {
    let mut child = Command::new(kitty_bin)
        .arg("@")
        .arg("--to")
        .arg(socket)
        .arg("ls")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;

    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                if !status.success() {
                    return None;
                }
                break;
            }
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(_) => return None,
        }
    }

    let mut out = String::new();
    child.stdout.take()?.read_to_string(&mut out).ok()?;
    let windows = parse_kitty_ls_json(socket, &out).ok()?;
    windows
        .into_iter()
        .find(|w| w.window_id == window_id)
        .map(|w| w.is_focused)
}

/// Posts a single NDJSON `CtlRequest::AgentEvent` to the daemon Unix socket with a short timeout.
/// Errors are ignored by callers so hooks never block or fail `agy`.
pub fn post_agent_event_sync(socket_path: &Path, event: &AgentEvent, timeout: Duration) -> bool {
    let Ok(mut stream) = UnixStream::connect(socket_path) else {
        return false;
    };
    let _ = stream.set_write_timeout(Some(timeout));
    let _ = stream.set_read_timeout(Some(timeout));
    let req = CtlRequest::AgentEvent {
        event: event.clone(),
    };
    let Ok(mut encoded) = serde_json::to_vec(&req) else {
        return false;
    };
    encoded.push(b'\n');
    if stream.write_all(&encoded).is_err() {
        return false;
    }
    let _ = stream.flush();
    // Wait briefly for daemon ack so the daemon handles the line before EOF.
    let mut ack = [0u8; 512];
    let _ = stream.read(&mut ack);
    true
}

/// Processes a single `agy` hook invocation synchronously.
/// Always returns the JSON string to write to stdout (`{"decision":"allow"}` for `PreToolUse`,
/// `{}` otherwise) and never returns an error.
pub fn handle_agy_hook(stdin_json: &str, env: &HookEnv) -> &'static str {
    let payload: AgyHookPayload = match serde_json::from_str(stdin_json) {
        Ok(p) => p,
        Err(_) => return "{}",
    };

    let event_name = payload.event_name();
    let stdout_json = agy_hook_stdout_json(event_name);

    let (pid, proc_start_time) = find_enclosing_agy_process(&env.proc_root, env.start_pid);
    let _ = fs::create_dir_all(&env.agents_dir);
    let desc_path = env.agents_dir.join(format!("{pid}.json"));
    let lock_path = env.agents_dir.join(format!(".{pid}.lock"));

    let _guard = FlockGuard::lock_exclusive(&lock_path).ok();
    let existing = read_descriptor(&desc_path);
    let existing_same_proc = existing.filter(|d| {
        match (d.proc_start_time, proc_start_time) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        }
    });

    let conv_id = payload
        .conversation_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);

    // Filter out foreign subagent conversations for this PID.
    if let (Some(tracked), Some(incoming)) = (
        existing_same_proc
            .as_ref()
            .and_then(|d| d.session_id.as_deref())
            .filter(|s| !s.is_empty()),
        conv_id.as_deref(),
    ) && tracked != incoming
    {
        return stdout_json;
    }

    let now = Utc::now().to_rfc3339();
    let cwd = payload
        .cwd
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| existing_same_proc.as_ref().map(|d| d.cwd.clone()))
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."));

    let kitty_socket = env
        .kitty_socket
        .clone()
        .or_else(|| existing_same_proc.as_ref().and_then(|d| d.kitty_socket.clone()));
    let kitty_window_id = env
        .kitty_window_id
        .or_else(|| existing_same_proc.as_ref().and_then(|d| d.kitty_window_id));
    let session_id = conv_id
        .clone()
        .or_else(|| existing_same_proc.as_ref().and_then(|d| d.session_id.clone()));
    let transcript_path = payload
        .transcript_path()
        .or_else(|| existing_same_proc.as_ref().and_then(|d| d.transcript_path.clone()));

    let mut state = existing_same_proc
        .as_ref()
        .map(|d| d.state.clone())
        .unwrap_or_else(|| "idle".to_string());
    let mut events_to_send: Vec<AgentEvent> = Vec::new();
    let mut force_register = false;

    match event_name {
        "SessionStart" => {
            force_register = true;
        }
        "PreInvocation" => {
            if payload.invocation_num == Some(0) || state != "working" {
                state = "working".to_string();
                events_to_send.push(AgentEvent::TurnStarted {
                    cli: AgentCli::Agy,
                    pid,
                    source: None,
                });
            }
        }
        "PreToolUse" => {
            if is_ask_question_tool(payload.tool_name()) {
                state = "waiting".to_string();
                let question =
                    parse_ask_question_payload(payload.tool_input(), payload.tool_use_id());
                events_to_send.push(AgentEvent::NeedsInput {
                    cli: AgentCli::Agy,
                    pid,
                    question,
                });
            }
        }
        "PostToolUse" => {
            if is_ask_question_tool(payload.tool_name()) {
                state = "working".to_string();
                let answer = extract_post_tool_use_answer(&payload);
                events_to_send.push(AgentEvent::QuestionAnswered {
                    cli: AgentCli::Agy,
                    pid,
                    answer,
                });
            }
        }
        "Stop" => {
            let fully_idle = payload.fully_idle.unwrap_or(true);
            let term_reason = payload.termination_reason.as_deref().unwrap_or("");
            if !fully_idle || term_reason == "TERMINAL_STEP_TYPE" {
                state = "working".to_string();
                events_to_send.push(AgentEvent::TurnStarted {
                    cli: AgentCli::Agy,
                    pid,
                    source: None,
                });
            } else {
                state = "idle".to_string();
                let kitty_focused = match (&kitty_socket, kitty_window_id) {
                    (Some(sock), Some(wid)) => query_kitty_window_focused_sync(
                        &env.kitty_bin,
                        sock,
                        wid,
                        env.kitty_timeout,
                    ),
                    _ => None,
                };
                let canceled = term_reason == "USER_CANCELED";
                let error = payload
                    .error
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned)
                    .or_else(|| {
                        if term_reason == "ERROR" {
                            Some("agy stopped with ERROR".to_string())
                        } else {
                            None
                        }
                    });
                events_to_send.push(AgentEvent::TurnCompleted {
                    cli: AgentCli::Agy,
                    pid,
                    kitty_focused,
                    error,
                    canceled,
                    session_id: session_id.clone(),
                });
            }
        }
        _ => {}
    }

    let resolved_title = session_id
        .as_deref()
        .and_then(|id| {
            env.agy_summaries_db_path
                .as_deref()
                .and_then(|db| crate::transcripts::lookup_agy_conversation_title(db, id))
        })
        .or_else(|| existing_same_proc.as_ref().and_then(|d| d.title.clone()));

    let is_new_or_changed = existing_same_proc.is_none()
        || existing_same_proc
            .as_ref()
            .is_some_and(|d| d.session_id != session_id || d.title != resolved_title);

    let descriptor = LockedAgentDescriptor {
        cli: AgentCli::Agy,
        pid,
        proc_start_time,
        session_id: session_id.clone(),
        title: resolved_title,
        transcript_path: transcript_path.clone(),
        cwd: cwd.clone(),
        kitty_socket: kitty_socket.clone(),
        kitty_window_id,
        state,
        ipc_socket: existing_same_proc.as_ref().and_then(|d| d.ipc_socket.clone()),
        updated_at: now,
    };

    let _ = write_descriptor_atomic(&desc_path, &descriptor);

    if force_register || (is_new_or_changed && !events_to_send.is_empty()) {
        let reg = AgentEvent::Registered {
            cli: AgentCli::Agy,
            pid,
            proc_start_time,
            cwd,
            kitty_socket,
            kitty_window_id,
            session_id,
            title: descriptor.title,
            transcript_path,
        };
        post_agent_event_sync(&env.daemon_socket, &reg, env.socket_timeout);
    }

    for ev in &events_to_send {
        post_agent_event_sync(&env.daemon_socket, ev, env.socket_timeout);
    }

    stdout_json
}
