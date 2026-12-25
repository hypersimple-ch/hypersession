use std::path::Path;

use hypersession_core::DispatchMode;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::transport::{OmpIpcRequest, TerminalTransport, TransportError};

pub const DEFAULT_AGY_ALTERNATE_SUBMIT_KEY: &str = "alt+m";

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

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", content = "value", rename_all = "snake_case")]
pub enum CliControlAction {
    SetModel(String),
    SetEffort(String),
    TogglePlan,
    Compact,
    Clear,
}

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
        CliControlAction::SetEffort(effort) => Some(OmpIpcRequest::SetEffort {
            effort: effort.clone(),
        }),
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
            send_slash_command(transport, sock, wid, &format!("/effort {effort}")).await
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
    let (sock, wid) = target.require_kitty()?;
    match action {
        CliControlAction::SetModel(model) => {
            send_slash_command(transport, sock, wid, &format!("/model {model}")).await
        }
        CliControlAction::SetEffort(effort) => {
            send_slash_command(transport, sock, wid, &format!("/effort {effort}")).await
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
