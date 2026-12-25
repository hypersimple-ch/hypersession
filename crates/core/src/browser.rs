use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const BROWSER_LIST_MAX_TABS: usize = 25;
pub const DEFAULT_SPECIAL_WORKSPACE: &str = "special:special";

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum BrowserError {
    #[error("invalid URL: {0}")]
    InvalidUrl(String),
    #[error("browser bridge not connected: {0}")]
    NotConnected(String),
    #[error("tab not found: {0}")]
    TabNotFound(i64),
    #[error("browser operation timed out: {0}")]
    Timeout(String),
    #[error("failed to launch browser: {0}")]
    LaunchFailed(String),
    #[error("compositor error: {0}")]
    Compositor(String),
    #[error("bridge error: {0}")]
    Bridge(String),
    #[error("{0}")]
    Other(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserTab {
    #[serde(rename = "tabId")]
    pub tab_id: i64,
    #[serde(rename = "windowId")]
    pub window_id: i64,
    pub title: String,
    pub url: String,
    pub active: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserOpenRequest {
    pub url: String,
    #[serde(default, rename = "newTab")]
    pub new_tab: bool,
    #[serde(default)]
    pub reload: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserOpenResult {
    pub url: String,
    #[serde(rename = "tabId", skip_serializing_if = "Option::is_none")]
    pub tab_id: Option<i64>,
    #[serde(rename = "windowId", skip_serializing_if = "Option::is_none")]
    pub window_id: Option<i64>,
    pub reused: bool,
    pub reloaded: bool,
    pub via_fallback: bool,
    pub workspace_shown: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserListResult {
    pub tabs: Vec<BrowserTab>,
    #[serde(rename = "totalCount")]
    pub total_count: usize,
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserFocusResult {
    #[serde(rename = "tabId")]
    pub tab_id: i64,
    #[serde(rename = "windowId", skip_serializing_if = "Option::is_none")]
    pub window_id: Option<i64>,
    pub workspace_shown: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserCloseResult {
    #[serde(rename = "tabId")]
    pub tab_id: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrowserHideResult {
    pub hidden: bool,
    pub compositor_active: bool,
}

/// Strictly validates that `raw` is an `http://` or `https://` URL with a non-empty host.
///
/// Rejects empty/whitespace input, control characters, internal whitespace, and non-web
/// schemes (`file://`, `chrome://`, `chrome-extension://`, `javascript:`, `data:`, `about:`, etc.).
pub fn validate_web_url(raw: &str) -> Result<String, BrowserError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(BrowserError::InvalidUrl("URL must not be empty".into()));
    }
    if trimmed.chars().any(|c| c.is_control() || c.is_whitespace()) {
        return Err(BrowserError::InvalidUrl(
            "URL must not contain control characters or whitespace".into(),
        ));
    }

    let rest = if let Some(after) = strip_prefix_ascii_case(trimmed, "http://") {
        after
    } else if let Some(after) = strip_prefix_ascii_case(trimmed, "https://") {
        after
    } else {
        return Err(BrowserError::InvalidUrl(format!(
            "only http:// and https:// URLs are allowed: {trimmed}"
        )));
    };

    let authority_end = rest
        .find(['/', '?', '#'])
        .unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() {
        return Err(BrowserError::InvalidUrl(format!(
            "URL is missing host: {trimmed}"
        )));
    }

    let host_port = authority
        .rsplit_once('@')
        .map(|(_, hp)| hp)
        .unwrap_or(authority);

    let host_valid = if let Some(after_open) = host_port.strip_prefix('[') {
        match after_open.split_once(']') {
            Some((ipv6, suffix)) => {
                !ipv6.is_empty()
                    && (suffix.is_empty() || is_valid_port_suffix(suffix))
            }
            None => false,
        }
    } else if let Some((host, port)) = host_port.rsplit_once(':') {
        !host.is_empty() && !port.is_empty() && port.chars().all(|c| c.is_ascii_digit())
    } else {
        !host_port.is_empty()
    };

    if !host_valid {
        return Err(BrowserError::InvalidUrl(format!(
            "URL has invalid host: {trimmed}"
        )));
    }

    Ok(trimmed.to_string())
}

fn strip_prefix_ascii_case<'a>(input: &'a str, prefix: &str) -> Option<&'a str> {
    if input.len() < prefix.len() {
        return None;
    }
    let (head, tail) = input.split_at(prefix.len());
    if head.eq_ignore_ascii_case(prefix) {
        Some(tail)
    } else {
        None
    }
}

fn is_valid_port_suffix(suffix: &str) -> bool {
    suffix
        .strip_prefix(':')
        .is_some_and(|port| !port.is_empty() && port.chars().all(|c| c.is_ascii_digit()))
}

fn is_web_url(url: &str) -> bool {
    validate_web_url(url).is_ok()
}

/// Filters tabs to valid `http://`/`https://` URLs, orders active tabs first preserving
/// relative order, records `total_count` before capping, and caps at `BROWSER_LIST_MAX_TABS`.
pub fn normalize_web_tabs(tabs: Vec<BrowserTab>) -> BrowserListResult {
    let mut active_tabs = Vec::new();
    let mut inactive_tabs = Vec::new();

    for tab in tabs {
        if !is_web_url(&tab.url) {
            continue;
        }
        if tab.active {
            active_tabs.push(tab);
        } else {
            inactive_tabs.push(tab);
        }
    }

    active_tabs.extend(inactive_tabs);
    let total_count = active_tabs.len();
    let truncated = total_count > BROWSER_LIST_MAX_TABS;
    active_tabs.truncate(BROWSER_LIST_MAX_TABS);

    BrowserListResult {
        tabs: active_tabs,
        total_count,
        truncated,
    }
}

/// Deep seam for controlling the live Chrome browser and compositor workspace visibility.
#[async_trait]
pub trait BrowserBackend: Send + Sync {
    async fn open_url(&self, request: &BrowserOpenRequest) -> Result<BrowserOpenResult, BrowserError>;
    async fn list_tabs(&self) -> Result<BrowserListResult, BrowserError>;
    async fn focus_tab(&self, tab_id: i64) -> Result<BrowserFocusResult, BrowserError>;
    async fn close_tab(&self, tab_id: i64) -> Result<BrowserCloseResult, BrowserError>;
    async fn hide(&self) -> Result<BrowserHideResult, BrowserError>;
}

/// Safe default `BrowserBackend` used when no browser integration is configured.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopBrowserBackend;

#[async_trait]
impl BrowserBackend for NoopBrowserBackend {
    async fn open_url(
        &self,
        _request: &BrowserOpenRequest,
    ) -> Result<BrowserOpenResult, BrowserError> {
        Err(BrowserError::NotConnected(
            "no browser backend configured".into(),
        ))
    }

    async fn list_tabs(&self) -> Result<BrowserListResult, BrowserError> {
        Err(BrowserError::NotConnected(
            "no browser backend configured".into(),
        ))
    }

    async fn focus_tab(&self, _tab_id: i64) -> Result<BrowserFocusResult, BrowserError> {
        Err(BrowserError::NotConnected(
            "no browser backend configured".into(),
        ))
    }

    async fn close_tab(&self, _tab_id: i64) -> Result<BrowserCloseResult, BrowserError> {
        Err(BrowserError::NotConnected(
            "no browser backend configured".into(),
        ))
    }

    async fn hide(&self) -> Result<BrowserHideResult, BrowserError> {
        Ok(BrowserHideResult {
            hidden: false,
            compositor_active: false,
        })
    }
}
