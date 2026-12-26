use std::path::Path;
use std::time::Duration;

use hypersession_core::DispatchMode;
use serde_json::Value;

use crate::transport::{OmpIpcRequest, TerminalTransport, TransportError};

pub const DEFAULT_AGY_ALTERNATE_SUBMIT_KEY: &str = "alt+m";
pub const DEFAULT_CONTROL_SETTLE_DELAY: Duration = Duration::from_millis(120);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum AgyQueuedMessagesMode {
    #[default]
    Queue,
    SendImmediately,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgyDispatchConfig {
    pub queued_messages: AgyQueuedMessagesMode,
    pub alternate_submit_key: Option<String>,
}

impl Default for AgyDispatchConfig {
    fn default() -> Self {
        Self {
            queued_messages: AgyQueuedMessagesMode::Queue,
            alternate_submit_key: Some(DEFAULT_AGY_ALTERNATE_SUBMIT_KEY.to_string()),
        }
    }
}

impl AgyDispatchConfig {
    /// Loads `queuedMessages` from `agy`'s `settings.json` and `prompt.submit_alternate`
    /// from the sibling `keybindings.json`, falling back to defaults when missing or invalid.
    pub fn load_from_settings_path(settings_path: Option<&Path>) -> Self {
        let Some(settings_path) = settings_path else {
            return Self::default();
        };

        let mut config = Self::default();

        if let Ok(raw) = std::fs::read_to_string(settings_path)
            && let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&raw)
            && obj
                .get("queuedMessages")
                .and_then(Value::as_str)
                .map(str::trim)
                == Some("send-immediately")
        {
            config.queued_messages = AgyQueuedMessagesMode::SendImmediately;
        }

        if let Some(keybindings_path) = settings_path.parent().map(|p| p.join("keybindings.json"))
            && let Ok(raw) = std::fs::read_to_string(keybindings_path)
            && let Ok(Value::Object(obj)) = serde_json::from_str::<Value>(&raw)
            && let Some(Value::Array(entries)) = obj.get("prompt.submit_alternate")
        {
            config.alternate_submit_key = entries
                .iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .find(|s| !s.is_empty())
                .map(ToOwned::to_owned);
        }

        config
    }

    /// Returns the Kitty key name to submit a message for the given `DispatchMode`.
    pub fn submit_key_for(&self, mode: DispatchMode) -> &str {
        match (mode, self.queued_messages) {
            (DispatchMode::Interrupt, _)
            | (DispatchMode::Steer, AgyQueuedMessagesMode::SendImmediately)
            | (DispatchMode::Queue, AgyQueuedMessagesMode::Queue) => "Enter",
            (DispatchMode::Steer, AgyQueuedMessagesMode::Queue)
            | (DispatchMode::Queue, AgyQueuedMessagesMode::SendImmediately) => {
                self.alternate_submit_key.as_deref().unwrap_or("Enter")
            }
        }
    }
}

pub use hypersession_core::CliControlAction;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentTarget<'a> {
    pub pid: u32,
    pub kitty_socket: Option<&'a str>,
    pub kitty_window_id: Option<u64>,
}

impl<'a> AgentTarget<'a> {
    pub(crate) fn require_kitty(&self) -> Result<(&'a str, u64), TransportError> {
        match (self.kitty_socket, self.kitty_window_id) {
            (Some(sock), Some(wid)) => Ok((sock, wid)),
            _ => Err(TransportError::SocketUnavailable(format!(
                "missing kitty target for agent pid {}",
                self.pid
            ))),
        }
    }
}

/// Dispatches a message to an `omp` Agent over its per-PID Unix IPC socket,
/// falling back transparently to Kitty text/key injection if IPC is unavailable.
pub async fn dispatch_omp(
    transport: &dyn TerminalTransport,
    target: AgentTarget<'_>,
    message: &str,
    mode: DispatchMode,
) -> Result<(), TransportError> {
    let ipc_req = OmpIpcRequest::Dispatch {
        text: message.to_string(),
        mode: Some(mode),
    };
    match transport.omp_ipc_request(target.pid, &ipc_req).await {
        Ok(resp) if resp.ok => return Ok(()),
        Ok(resp) => {
            return Err(TransportError::Other(
                resp.error
                    .unwrap_or_else(|| "omp IPC dispatch rejected".to_string()),
            ));
        }
        Err(TransportError::OmpIpcUnavailable(_)) => {}
        Err(err) => return Err(err),
    }

    let (sock, wid) = target.require_kitty()?;
    if mode == DispatchMode::Interrupt {
        transport.send_key(sock, wid, &["Escape"]).await?;
    }
    transport.send_text(sock, wid, message, true).await?;
    transport.send_key(sock, wid, &["Enter"]).await?;
    Ok(())
}

/// Cancels a running `omp` turn via IPC, falling back to `Escape` over Kitty if IPC is unavailable.
pub async fn cancel_omp(
    transport: &dyn TerminalTransport,
    target: AgentTarget<'_>,
) -> Result<(), TransportError> {
    match transport
        .omp_ipc_request(target.pid, &OmpIpcRequest::Cancel)
        .await
    {
        Ok(resp) if resp.ok => return Ok(()),
        Ok(resp) => {
            return Err(TransportError::Other(
                resp.error
                    .unwrap_or_else(|| "omp IPC cancel rejected".to_string()),
            ));
        }
        Err(TransportError::OmpIpcUnavailable(_)) => {}
        Err(err) => return Err(err),
    }

    let (sock, wid) = target.require_kitty()?;
    transport.send_key(sock, wid, &["Escape"]).await
}

/// Lists available models from an `omp` Agent over its IPC socket.
pub async fn list_omp_models(
    transport: &dyn TerminalTransport,
    pid: u32,
) -> Result<Vec<String>, TransportError> {
    let resp = transport
        .omp_ipc_request(pid, &OmpIpcRequest::ListModels)
        .await?;
    if !resp.ok {
        return Err(TransportError::Other(
            resp.error
                .unwrap_or_else(|| "omp IPC list_models rejected".to_string()),
        ));
    }
    Ok(resp.models.unwrap_or_default())
}

/// Executes a CLI-native control action on an `omp` Agent via IPC,
/// falling back to Kitty text/key injection when IPC is unavailable (or for `/clear`).
pub async fn control_omp(
    transport: &dyn TerminalTransport,
    target: AgentTarget<'_>,
    action: &CliControlAction,
) -> Result<(), TransportError> {
    let ipc_req = match action {
        CliControlAction::SetModel(model) => Some(OmpIpcRequest::SetModel {
            model: model.clone(),
        }),
        CliControlAction::SetEffort(effort) => {
            let (_, bare_effort) = parse_effort_spec(effort);
            Some(OmpIpcRequest::SetEffort {
                effort: bare_effort.to_string(),
            })
        }
        CliControlAction::Compact => Some(OmpIpcRequest::Compact { instructions: None }),
        CliControlAction::TogglePlan | CliControlAction::Clear => None,
    };

    if let Some(req) = ipc_req {
        match transport.omp_ipc_request(target.pid, &req).await {
            Ok(resp) if resp.ok => return Ok(()),
            Ok(resp) => {
                return Err(TransportError::Other(
                    resp.error
                        .unwrap_or_else(|| "omp IPC control rejected".to_string()),
                ));
            }
            Err(TransportError::OmpIpcUnavailable(_)) => {}
            Err(err) => return Err(err),
        }
    }

    let (sock, wid) = target.require_kitty()?;
    match action {
        CliControlAction::SetModel(model) => {
            send_slash_command(transport, sock, wid, &format!("/model {model}")).await
        }
        CliControlAction::SetEffort(effort) => {
            let (_, bare_effort) = parse_effort_spec(effort);
            send_slash_command(transport, sock, wid, &format!("/effort {bare_effort}")).await
        }
        CliControlAction::TogglePlan => send_plan_toggle(transport, sock, wid).await,
        CliControlAction::Compact => send_slash_command(transport, sock, wid, "/compact").await,
        CliControlAction::Clear => send_slash_command(transport, sock, wid, "/clear").await,
    }
}

/// Dispatches a message to an `agy` Agent via Kitty bracketed paste using `config`
/// to choose between `Enter` and `prompt.submit_alternate` (`alt+m` by default).
/// Sends `Escape` first ONLY on `DispatchMode::Interrupt`.
pub async fn dispatch_agy_with_config(
    transport: &dyn TerminalTransport,
    target: AgentTarget<'_>,
    message: &str,
    mode: DispatchMode,
    config: &AgyDispatchConfig,
) -> Result<(), TransportError> {
    let (sock, wid) = target.require_kitty()?;
    if mode == DispatchMode::Interrupt {
        transport.send_key(sock, wid, &["Escape"]).await?;
    }
    transport.send_text(sock, wid, message, true).await?;
    transport
        .send_key(sock, wid, &[config.submit_key_for(mode)])
        .await?;
    Ok(())
}

/// Dispatches a message to an `agy` Agent via Kitty bracketed paste using default `agy` config:
/// `Steer` submits mid-turn via `alt+m`, `Queue` defers until turn end via `Enter`,
/// and `Interrupt` sends `Escape` followed by `Enter`.
pub async fn dispatch_agy(
    transport: &dyn TerminalTransport,
    target: AgentTarget<'_>,
    message: &str,
    mode: DispatchMode,
) -> Result<(), TransportError> {
    dispatch_agy_with_config(transport, target, message, mode, &AgyDispatchConfig::default()).await
}

/// Cancels a running `agy` turn via `Escape`.
pub async fn cancel_agy(
    transport: &dyn TerminalTransport,
    target: AgentTarget<'_>,
) -> Result<(), TransportError> {
    let (sock, wid) = target.require_kitty()?;
    transport.send_key(sock, wid, &["Escape"]).await
}

/// Executes a CLI-native control action on an `agy` Agent over Kitty.
pub async fn control_agy(
    transport: &dyn TerminalTransport,
    target: AgentTarget<'_>,
    action: &CliControlAction,
) -> Result<(), TransportError> {
    control_agy_with_delay(transport, target, action, DEFAULT_CONTROL_SETTLE_DELAY).await
}

/// Executes a CLI-native control action on an `agy` Agent over Kitty with an explicit
/// settle delay between TUI keypresses and screen polling.
///
/// For `CliControlAction::SetEffort`, standalone models use `/effort <level>`.
/// If `agy` reports that effort isn't adjustable for Orchestrator (or when the effort
/// value uses an explicit `planner:`, `executor:`, or `both:` prefix), this drives the
/// interactive `/model` picker to adjust the target Orchestrator role(s).
pub async fn control_agy_with_delay(
    transport: &dyn TerminalTransport,
    target: AgentTarget<'_>,
    action: &CliControlAction,
    settle_delay: Duration,
) -> Result<(), TransportError> {
    let (sock, wid) = target.require_kitty()?;
    match action {
        CliControlAction::SetModel(model) => {
            send_slash_command(transport, sock, wid, &format!("/model {model}")).await
        }
        CliControlAction::SetEffort(raw_effort) => {
            let (explicit_role, effort_str) = parse_effort_spec(raw_effort);
            if let Some(role) = explicit_role {
                return set_agy_orchestrator_effort(
                    transport,
                    sock,
                    wid,
                    role,
                    effort_str,
                    settle_delay,
                )
                .await;
            }

            // If the live AGY status bar already shows Orchestrator, go straight to the
            // interactive /model picker instead of sending a doomed `/effort` command.
            if let Ok(pre_screen) = transport.get_text(sock, wid, 8).await
                && let Some((model, _)) = parse_agy_statusline_model_and_effort(&pre_screen)
                && model.to_ascii_lowercase().starts_with("orchestrator")
            {
                return set_agy_orchestrator_effort(
                    transport,
                    sock,
                    wid,
                    OrchestratorEffortTarget::Planner,
                    effort_str,
                    settle_delay,
                )
                .await;
            }

            send_slash_command(transport, sock, wid, &format!("/effort {effort_str}")).await?;

            if !settle_delay.is_zero() {
                tokio::time::sleep(settle_delay).await;
            }
            let mut screen = transport
                .get_text(sock, wid, 30)
                .await
                .ok()
                .unwrap_or_default();
            if !settle_delay.is_zero() {
                for _ in 0..3 {
                    if screen_shows_effort_response(&screen) {
                        break;
                    }
                    tokio::time::sleep(settle_delay).await;
                    screen = transport
                        .get_text(sock, wid, 30)
                        .await
                        .ok()
                        .unwrap_or_default();
                }
            }

            if !screen_reports_orchestrator_effort_unadjustable(&screen) {
                return Ok(());
            }

            set_agy_orchestrator_effort(
                transport,
                sock,
                wid,
                OrchestratorEffortTarget::Planner,
                effort_str,
                settle_delay,
            )
            .await
        }
        CliControlAction::TogglePlan => send_plan_toggle(transport, sock, wid).await,
        CliControlAction::Compact => send_slash_command(transport, sock, wid, "/compact").await,
        CliControlAction::Clear => send_slash_command(transport, sock, wid, "/clear").await,
    }
}

/// Dispatches an `agy` slash command through Kitty using `config` to pick between
/// `Enter` and `prompt.submit_alternate` (`alt+m` by default).
/// Sends `Escape` first ONLY on `DispatchMode::Interrupt`.
pub async fn dispatch_agy_slash_command_with_config(
    transport: &dyn TerminalTransport,
    target: AgentTarget<'_>,
    command_text: &str,
    mode: DispatchMode,
    config: &AgyDispatchConfig,
) -> Result<(), TransportError> {
    let (sock, wid) = target.require_kitty()?;
    if mode == DispatchMode::Interrupt {
        transport.send_key(sock, wid, &["Escape"]).await?;
    }
    let bracketed = command_text.contains('\n') || command_text.contains('\r');
    transport.send_text(sock, wid, command_text, bracketed).await?;
    transport
        .send_key(sock, wid, &[config.submit_key_for(mode)])
        .await?;
    Ok(())
}

/// Dispatches a slash command (such as `/grill-me ...` for `agy` or `/skill:grill-me ...` for `omp`)
/// directly through Kitty so the host CLI's interactive slash-command parser expands it.
/// Sends `Escape` first ONLY on `DispatchMode::Interrupt`.
pub async fn dispatch_slash_command(
    transport: &dyn TerminalTransport,
    target: AgentTarget<'_>,
    command_text: &str,
    mode: DispatchMode,
) -> Result<(), TransportError> {
    let (sock, wid) = target.require_kitty()?;
    if mode == DispatchMode::Interrupt {
        transport.send_key(sock, wid, &["Escape"]).await?;
    }
    let bracketed = command_text.contains('\n') || command_text.contains('\r');
    transport.send_text(sock, wid, command_text, bracketed).await?;
    transport.send_key(sock, wid, &["Enter"]).await?;
    Ok(())
}

async fn send_slash_command(
    transport: &dyn TerminalTransport,
    socket: &str,
    window_id: u64,
    command: &str,
) -> Result<(), TransportError> {
    transport.send_text(socket, window_id, command, false).await?;
    transport.send_key(socket, window_id, &["Enter"]).await
}

fn screen_indicates_plan_mode(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("plan mode") || lower.contains("[plan]") || lower.contains("mode: plan")
}

/// Toggles plan mode via `Shift+Tab` and verifies via screen text check (up to 3 presses if unchanged).
async fn send_plan_toggle(
    transport: &dyn TerminalTransport,
    socket: &str,
    window_id: u64,
) -> Result<(), TransportError> {
    let before = transport
        .get_text(socket, window_id, 20)
        .await
        .ok()
        .map(|s| screen_indicates_plan_mode(&s));

    for _ in 0..3 {
        transport.send_key(socket, window_id, &["Shift+Tab"]).await?;
        let Some(was_plan) = before else {
            return Ok(());
        };
        let after = transport
            .get_text(socket, window_id, 20)
            .await
            .ok()
            .map(|s| screen_indicates_plan_mode(&s));
        match after {
            Some(is_plan) if is_plan != was_plan => return Ok(()),
            None => return Ok(()),
            Some(_) => continue,
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum EffortLevel {
    Minimal,
    Low,
    Medium,
    High,
    XHigh,
    Max,
}

impl EffortLevel {
    fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "minimal" => Some(Self::Minimal),
            "low" => Some(Self::Low),
            "medium" => Some(Self::Medium),
            "high" => Some(Self::High),
            "xhigh" | "x-high" | "extra" | "extra-high" | "extra_high" => Some(Self::XHigh),
            "max" => Some(Self::Max),
            _ => None,
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Minimal => "minimal",
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OrchestratorEffortTarget {
    Planner,
    Executor,
    Both,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OrchestratorRoleKind {
    Planner,
    Executor,
}

impl std::fmt::Display for OrchestratorRoleKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Planner => f.write_str("Planner"),
            Self::Executor => f.write_str("Executor"),
        }
    }
}

fn parse_effort_spec(raw: &str) -> (Option<OrchestratorEffortTarget>, &str) {
    let trimmed = raw.trim();
    if let Some((prefix, rest)) = trimmed.split_once(':') {
        let target = match prefix.trim().to_ascii_lowercase().as_str() {
            "planner" => Some(OrchestratorEffortTarget::Planner),
            "executor" => Some(OrchestratorEffortTarget::Executor),
            "both" => Some(OrchestratorEffortTarget::Both),
            _ => None,
        };
        if target.is_some() {
            return (target, rest.trim());
        }
    }
    (None, trimmed)
}

fn last_non_empty_lines(screen: &str, count: usize) -> Vec<&str> {
    let mut lines: Vec<&str> = screen.lines().filter(|l| !l.trim().is_empty()).collect();
    if lines.len() > count {
        lines.drain(..lines.len() - count);
    }
    lines
}

fn screen_reports_orchestrator_effort_unadjustable(screen: &str) -> bool {
    let lower = screen.to_ascii_lowercase();
    let slice = if let Some(idx) = lower.rfind("> /effort") {
        &lower[idx..]
    } else {
        let tail = last_non_empty_lines(screen, 12)
            .join("\n")
            .to_ascii_lowercase();
        return tail.contains("effort isn't adjustable for orchestrator")
            || tail.contains("effort isn\u{2019}t adjustable for orchestrator");
    };
    slice.contains("effort isn't adjustable for orchestrator")
        || slice.contains("effort isn\u{2019}t adjustable for orchestrator")
}

fn screen_shows_effort_response(screen: &str) -> bool {
    let lower = screen.to_ascii_lowercase();
    let tail_owned;
    let slice = if let Some(idx) = lower.rfind("> /effort") {
        &lower[idx..]
    } else {
        tail_owned = last_non_empty_lines(screen, 12)
            .join("\n")
            .to_ascii_lowercase();
        &tail_owned
    };
    slice.contains("effort set to")
        || slice.contains("effort isn't adjustable")
        || slice.contains("effort isn\u{2019}t adjustable")
        || slice.contains("not adjustable")
        || slice.contains("unknown effort")
        || slice.contains("invalid effort")
        || slice.contains("⎿")
}

fn screen_shows_model_picker(screen: &str) -> bool {
    screen.contains("Switch Model") || screen.contains("tab Next Field")
}

fn is_valid_effort_token(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "none" | "minimal" | "low" | "medium" | "high" | "xhigh" | "x-high" | "max"
    )
}

fn has_agy_statusline_marker(line: &str) -> bool {
    line.contains("[accept-edits]")
        || line.contains("[plan]")
        || line.contains("[auto]")
        || line.contains("[ask]")
        || line.contains("%─")
        || line.contains("1M─")
        || line.contains("k─")
}

/// Parses the active model and optional effort/thinking level from the bottom AGY status bar.
pub fn parse_agy_statusline_model_and_effort(screen: &str) -> Option<(String, Option<String>)> {
    for line in last_non_empty_lines(screen, 4).into_iter().rev() {
        let trimmed = line.trim();
        let has_marker = has_agy_statusline_marker(trimmed);

        if let Some(orch_idx) = trimmed.rfind("Orchestrator (") {
            let candidate = trimmed[orch_idx..].trim();
            if let Some(open) = candidate.rfind('(')
                && let Some(close) = candidate.rfind(')')
                && open < close
            {
                let inner = candidate[open + 1..close].trim();
                let before = candidate[..open].trim();
                if let Some((p, e)) = inner.split_once('/')
                    && is_valid_effort_token(p)
                    && is_valid_effort_token(e)
                {
                    let model = if before.is_empty() {
                        "Orchestrator".to_string()
                    } else {
                        before.to_string()
                    };
                    let effort = format!(
                        "planner={}, executor={}",
                        p.trim().to_ascii_lowercase(),
                        e.trim().to_ascii_lowercase()
                    );
                    return Some((model, Some(effort)));
                }
                if is_valid_effort_token(inner) && !before.is_empty() {
                    let effort = format!("planner={}", inner.to_ascii_lowercase());
                    return Some((before.to_string(), Some(effort)));
                }
            }
            if has_marker {
                return Some((candidate.to_string(), None));
            }
        }

        if !has_marker {
            continue;
        }

        // Standalone model segment on the right side of the status bar, separated by 2+ spaces.
        if let Some(segment) = trimmed
            .rsplit("  ")
            .map(str::trim)
            .find(|s| !s.is_empty())
            && let Some(open) = segment.rfind('(')
            && let Some(close) = segment.rfind(')')
            && open < close
            && segment[close + 1..].trim().is_empty()
        {
            let inner = segment[open + 1..close].trim();
            let model_name = segment[..open].trim();
            if !model_name.is_empty() && is_valid_effort_token(inner) {
                return Some((
                    model_name.to_string(),
                    Some(inner.to_ascii_lowercase()),
                ));
            }
        }
    }
    None
}

/// Infers a standalone effort/thinking level from a model name or alias.
/// Returns `None` for Orchestrator models or when no level suffix is present.
pub fn infer_effort_from_model_name(model: &str) -> Option<String> {
    let trimmed = model.trim();
    if trimmed.is_empty() || trimmed.to_ascii_lowercase().contains("orchestrator") {
        return None;
    }
    if let (Some(open), Some(close)) = (trimmed.rfind('('), trimmed.rfind(')'))
        && open < close
        && trimmed[close + 1..].trim().is_empty()
    {
        let inner = trimmed[open + 1..close].trim().to_ascii_lowercase();
        if is_valid_effort_token(&inner) {
            return Some(inner);
        }
    }
    let lower = trimmed.to_ascii_lowercase();
    for suffix in ["-minimal", "-low", "-medium", "-high", "-xhigh", "-x-high", "-max"] {
        if lower.ends_with(suffix) {
            return Some(suffix.trim_start_matches('-').to_string());
        }
    }
    None
}

fn parse_role_effort_map(previous: Option<&str>) -> (Option<String>, Option<String>) {
    let mut planner = None;
    let mut executor = None;
    if let Some(prev) = previous {
        for part in prev.split(',') {
            let trimmed = part.trim();
            if let Some(val) = trimmed.strip_prefix("planner=") {
                let v = val.trim();
                if !v.is_empty() {
                    planner = Some(v.to_string());
                }
            } else if let Some(val) = trimmed.strip_prefix("executor=") {
                let v = val.trim();
                if !v.is_empty() {
                    executor = Some(v.to_string());
                }
            }
        }
    }
    (planner, executor)
}

/// Formats the updated `Agent::effort` string after a `SetEffort` action,
/// preserving the untouched role when an AGY Orchestrator agent stores `planner=..., executor=...`.
pub fn format_updated_effort(previous: Option<&str>, raw_effort: &str) -> String {
    let (role, level_raw) = parse_effort_spec(raw_effort);
    let level = level_raw.trim().to_ascii_lowercase();
    let has_role_prefix =
        previous.is_some_and(|p| p.contains("planner=") || p.contains("executor="));

    match role {
        Some(OrchestratorEffortTarget::Both) => {
            format!("planner={level}, executor={level}")
        }
        Some(OrchestratorEffortTarget::Planner) => {
            let (_, executor) = parse_role_effort_map(previous);
            match executor {
                Some(exec) => format!("planner={level}, executor={exec}"),
                None => format!("planner={level}"),
            }
        }
        Some(OrchestratorEffortTarget::Executor) => {
            let (planner, _) = parse_role_effort_map(previous);
            match planner {
                Some(plan) => format!("planner={plan}, executor={level}"),
                None => format!("executor={level}"),
            }
        }
        None if has_role_prefix => {
            let (_, executor) = parse_role_effort_map(previous);
            match executor {
                Some(exec) => format!("planner={level}, executor={exec}"),
                None => format!("planner={level}"),
            }
        }
        None => level,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct OrchestratorPickerState {
    focused_effort_role: Option<OrchestratorRoleKind>,
    planner_effort: Option<EffortLevel>,
    executor_effort: Option<EffortLevel>,
}

impl OrchestratorPickerState {
    fn effort_for(self, role: OrchestratorRoleKind) -> Option<EffortLevel> {
        match role {
            OrchestratorRoleKind::Planner => self.planner_effort,
            OrchestratorRoleKind::Executor => self.executor_effort,
        }
    }
}

fn parse_effort_from_role_line(line: &str) -> Option<(EffortLevel, bool)> {
    let (_, after_effort) = line.split_once("Effort")?;
    if let (Some(open), Some(close)) = (after_effort.rfind('['), after_effort.rfind(']'))
        && open < close
        && let Some(level) = EffortLevel::parse(&after_effort[open + 1..close])
    {
        return Some((level, true));
    }

    let last_token = after_effort
        .split_whitespace()
        .last()?
        .trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '-' && c != '_');
    EffortLevel::parse(last_token).map(|level| (level, false))
}

fn parse_orchestrator_picker_state(screen: &str) -> Option<OrchestratorPickerState> {
    // Isolate the /model picker dialog BEFORE searching for "Orchestrator" so the
    // bottom AGY status bar (`Orchestrator (Neon/Helium) (medium/medium)`) never shadows it.
    let picker_region = if let Some(start) = screen.rfind("Switch Model") {
        let after_header = &screen[start..];
        after_header.split("Keyboard:").next().unwrap_or(after_header)
    } else if let Some(kb) = screen.rfind("Keyboard:") {
        &screen[..kb]
    } else {
        screen
    };
    let section = match picker_region.rfind("Orchestrator") {
        Some(idx) => &picker_region[idx..],
        None => return None,
    };

    let effort_lines: Vec<&str> = section
        .lines()
        .filter(|line| line.contains("Effort") && parse_effort_from_role_line(line).is_some())
        .collect();

    if effort_lines.len() < 2 {
        return None;
    }

    let planner_line = effort_lines[effort_lines.len() - 2];
    let executor_line = effort_lines[effort_lines.len() - 1];

    let (planner_effort, planner_focused) = parse_effort_from_role_line(planner_line)
        .map(|(l, f)| (Some(l), f))
        .unwrap_or((None, false));
    let (executor_effort, executor_focused) = parse_effort_from_role_line(executor_line)
        .map(|(l, f)| (Some(l), f))
        .unwrap_or((None, false));

    let focused_effort_role = if planner_focused {
        Some(OrchestratorRoleKind::Planner)
    } else if executor_focused {
        Some(OrchestratorRoleKind::Executor)
    } else {
        None
    };

    Some(OrchestratorPickerState {
        focused_effort_role,
        planner_effort,
        executor_effort,
    })
}

async fn set_agy_orchestrator_effort(
    transport: &dyn TerminalTransport,
    socket: &str,
    window_id: u64,
    target_role: OrchestratorEffortTarget,
    effort_str: &str,
    settle_delay: Duration,
) -> Result<(), TransportError> {
    let target_effort = EffortLevel::parse(effort_str).ok_or_else(|| {
        TransportError::Other(format!(
            "unsupported effort level '{effort_str}' (expected minimal, low, medium, high, xhigh, or max)"
        ))
    })?;

    send_slash_command(transport, socket, window_id, "/model").await?;

    let max_polls = if settle_delay.is_zero() { 1 } else { 8 };
    let mut initial_state = None;
    let mut saw_picker_without_orchestrator = false;
    for _ in 0..max_polls {
        if !settle_delay.is_zero() {
            tokio::time::sleep(settle_delay).await;
        }
        let screen = transport.get_text(socket, window_id, 60).await?;
        if let Some(state) = parse_orchestrator_picker_state(&screen) {
            initial_state = Some(state);
            break;
        }
        if screen_shows_model_picker(&screen) {
            saw_picker_without_orchestrator = true;
            break;
        }
    }

    let Some(mut state) = initial_state else {
        let _ = transport.send_key(socket, window_id, &["Escape"]).await;
        if saw_picker_without_orchestrator {
            return Err(TransportError::Other(
                "agent is not currently using Orchestrator in /model picker".to_string(),
            ));
        }
        return Err(TransportError::Other(
            "failed to open agy /model picker for Orchestrator effort".to_string(),
        ));
    };

    let result = adjust_orchestrator_roles(
        transport,
        socket,
        window_id,
        &mut state,
        target_role,
        target_effort,
        settle_delay,
    )
    .await;

    if let Err(err) = result {
        let _ = transport.send_key(socket, window_id, &["Escape"]).await;
        return Err(err);
    }

    transport.send_key(socket, window_id, &["Enter"]).await
}

async fn adjust_orchestrator_roles(
    transport: &dyn TerminalTransport,
    socket: &str,
    window_id: u64,
    state: &mut OrchestratorPickerState,
    target_role: OrchestratorEffortTarget,
    target_effort: EffortLevel,
    settle_delay: Duration,
) -> Result<(), TransportError> {
    let roles: &[OrchestratorRoleKind] = match target_role {
        OrchestratorEffortTarget::Planner => &[OrchestratorRoleKind::Planner],
        OrchestratorEffortTarget::Executor => &[OrchestratorRoleKind::Executor],
        OrchestratorEffortTarget::Both => &[
            OrchestratorRoleKind::Planner,
            OrchestratorRoleKind::Executor,
        ],
    };

    for &role in roles {
        let mut focused = state.focused_effort_role == Some(role);
        if !focused {
            for _ in 0..5 {
                transport.send_key(socket, window_id, &["Tab"]).await?;
                if !settle_delay.is_zero() {
                    tokio::time::sleep(settle_delay).await;
                }
                let screen = transport.get_text(socket, window_id, 60).await?;
                if let Some(next_state) = parse_orchestrator_picker_state(&screen) {
                    *state = next_state;
                    if state.focused_effort_role == Some(role) {
                        focused = true;
                        break;
                    }
                }
            }
        }
        if !focused {
            return Err(TransportError::Other(format!(
                "failed to focus Orchestrator {role} Effort control in /model picker"
            )));
        }

        let mut reached = false;
        for _ in 0..6 {
            let current = state.effort_for(role).ok_or_else(|| {
                TransportError::Other(format!(
                    "could not read current Orchestrator {role} effort in /model picker"
                ))
            })?;
            if current == target_effort {
                reached = true;
                break;
            }
            let key = if current < target_effort {
                "Right"
            } else {
                "Left"
            };
            transport.send_key(socket, window_id, &[key]).await?;
            if !settle_delay.is_zero() {
                tokio::time::sleep(settle_delay).await;
            }
            let screen = transport.get_text(socket, window_id, 60).await?;
            let next_state = parse_orchestrator_picker_state(&screen).ok_or_else(|| {
                TransportError::Other(format!(
                    "lost Orchestrator /model picker while adjusting {role} effort"
                ))
            })?;
            if next_state.effort_for(role) == Some(current) {
                return Err(TransportError::Other(format!(
                    "Orchestrator {role} model does not support effort '{}' (clamped at '{}')",
                    target_effort.as_str(),
                    current.as_str()
                )));
            }
            *state = next_state;
        }

        if !reached {
            return Err(TransportError::Other(format!(
                "failed to set Orchestrator {role} effort to '{}'",
                target_effort.as_str()
            )));
        }
    }

    Ok(())
}
