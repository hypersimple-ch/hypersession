use std::path::PathBuf;
use std::sync::Mutex;

use async_trait::async_trait;

use crate::{
    Agent, AgentCli, AgentStatus, BrowserBackend, BrowserCloseResult, BrowserError,
    BrowserFocusResult, BrowserHideResult, BrowserListResult, BrowserOpenRequest,
    BrowserOpenResult, BrowserTab, normalize_web_tabs, validate_web_url,
};

pub fn sample_agent(id: &str, cli: AgentCli, pid: u32) -> Agent {
    Agent {
        id: id.to_string(),
        cli,
        name: id.to_string(),
        adopted: false,
        pid,
        proc_start_time: None,
        kitty_socket: None,
        kitty_window_id: None,
        session_id: None,
        session_name: None,
        transcript_path: None,
        repo_path: PathBuf::from("/tmp/repo"),
        worktree_path: None,
        branch_name: None,
        model: None,
        effort: None,
        status: AgentStatus::Idle,
        previous_status: None,
        attention_since: None,
        last_summary: None,
        needs_from_user: None,
        pending_question: None,
        last_turn_source: None,
        last_cursor: None,
        created_at: "2026-12-24T00:00:00Z".to_string(),
        updated_at: "2026-12-24T00:00:00Z".to_string(),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FakeBrowserCall {
    OpenUrl(BrowserOpenRequest),
    ListTabs,
    FocusTab(i64),
    CloseTab(i64),
    Hide,
}

pub struct FakeBrowserBackend {
    pub connected: Mutex<bool>,
    pub tabs: Mutex<Vec<BrowserTab>>,
    pub next_tab_id: Mutex<i64>,
    pub calls: Mutex<Vec<FakeBrowserCall>>,
    pub hide_error: Mutex<Option<BrowserError>>,
    pub compositor_active: Mutex<bool>,
    pub workspace_shown: Mutex<bool>,
}

impl Default for FakeBrowserBackend {
    fn default() -> Self {
        Self {
            connected: Mutex::new(true),
            tabs: Mutex::new(Vec::new()),
            next_tab_id: Mutex::new(1),
            calls: Mutex::new(Vec::new()),
            hide_error: Mutex::new(None),
            compositor_active: Mutex::new(true),
            workspace_shown: Mutex::new(false),
        }
    }
}

impl FakeBrowserBackend {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn hide_call_count(&self) -> usize {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|c| matches!(c, FakeBrowserCall::Hide))
            .count()
    }
}

#[async_trait]
impl BrowserBackend for FakeBrowserBackend {
    async fn open_url(
        &self,
        request: &BrowserOpenRequest,
    ) -> Result<BrowserOpenResult, BrowserError> {
        let url = validate_web_url(&request.url)?;
        self.calls
            .lock()
            .unwrap()
            .push(FakeBrowserCall::OpenUrl(BrowserOpenRequest {
                url: url.clone(),
                new_tab: request.new_tab,
                reload: request.reload,
            }));

        if !*self.connected.lock().unwrap() {
            *self.workspace_shown.lock().unwrap() = true;
            return Ok(BrowserOpenResult {
                url,
                tab_id: None,
                window_id: None,
                reused: false,
                reloaded: false,
                via_fallback: true,
                workspace_shown: true,
            });
        }

        let mut tabs = self.tabs.lock().unwrap();
        if !request.new_tab
            && let Some(pos) = tabs.iter().position(|t| t.url == url)
        {
            let tab_id = tabs[pos].tab_id;
            let window_id = tabs[pos].window_id;
            for t in tabs.iter_mut() {
                if t.window_id == window_id {
                    t.active = t.tab_id == tab_id;
                }
            }
            *self.workspace_shown.lock().unwrap() = true;
            return Ok(BrowserOpenResult {
                url,
                tab_id: Some(tab_id),
                window_id: Some(window_id),
                reused: true,
                reloaded: request.reload,
                via_fallback: false,
                workspace_shown: true,
            });
        }

        let mut next = self.next_tab_id.lock().unwrap();
        let tab_id = *next;
        *next += 1;
        let window_id = 1;
        for t in tabs.iter_mut() {
            if t.window_id == window_id {
                t.active = false;
            }
        }
        tabs.push(BrowserTab {
            tab_id,
            window_id,
            title: format!("Tab {tab_id}"),
            url: url.clone(),
            active: true,
        });
        *self.workspace_shown.lock().unwrap() = true;

        Ok(BrowserOpenResult {
            url,
            tab_id: Some(tab_id),
            window_id: Some(window_id),
            reused: false,
            reloaded: false,
            via_fallback: false,
            workspace_shown: true,
        })
    }

    async fn list_tabs(&self) -> Result<BrowserListResult, BrowserError> {
        self.calls.lock().unwrap().push(FakeBrowserCall::ListTabs);
        if !*self.connected.lock().unwrap() {
            return Err(BrowserError::NotConnected("fake disconnected".into()));
        }
        let tabs = self.tabs.lock().unwrap().clone();
        Ok(normalize_web_tabs(tabs))
    }

    async fn focus_tab(&self, tab_id: i64) -> Result<BrowserFocusResult, BrowserError> {
        self.calls
            .lock()
            .unwrap()
            .push(FakeBrowserCall::FocusTab(tab_id));
        if !*self.connected.lock().unwrap() {
            return Err(BrowserError::NotConnected("fake disconnected".into()));
        }
        let mut tabs = self.tabs.lock().unwrap();
        let Some(pos) = tabs.iter().position(|t| t.tab_id == tab_id) else {
            return Err(BrowserError::TabNotFound(tab_id));
        };
        let window_id = tabs[pos].window_id;
        for t in tabs.iter_mut() {
            if t.window_id == window_id {
                t.active = t.tab_id == tab_id;
            }
        }
        *self.workspace_shown.lock().unwrap() = true;
        Ok(BrowserFocusResult {
            tab_id,
            window_id: Some(window_id),
            workspace_shown: true,
        })
    }

    async fn close_tab(&self, tab_id: i64) -> Result<BrowserCloseResult, BrowserError> {
        self.calls
            .lock()
            .unwrap()
            .push(FakeBrowserCall::CloseTab(tab_id));
        if !*self.connected.lock().unwrap() {
            return Err(BrowserError::NotConnected("fake disconnected".into()));
        }
        let mut tabs = self.tabs.lock().unwrap();
        let Some(pos) = tabs.iter().position(|t| t.tab_id == tab_id) else {
            return Err(BrowserError::TabNotFound(tab_id));
        };
        tabs.remove(pos);
        Ok(BrowserCloseResult { tab_id })
    }

    async fn hide(&self) -> Result<BrowserHideResult, BrowserError> {
        self.calls.lock().unwrap().push(FakeBrowserCall::Hide);
        if let Some(err) = self.hide_error.lock().unwrap().clone() {
            return Err(err);
        }
        let was_shown = *self.workspace_shown.lock().unwrap();
        *self.workspace_shown.lock().unwrap() = false;
        let compositor_active = *self.compositor_active.lock().unwrap();
        Ok(BrowserHideResult {
            hidden: compositor_active && was_shown,
            compositor_active,
        })
    }
}
