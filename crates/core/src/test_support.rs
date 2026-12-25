use std::path::PathBuf;

use crate::{Agent, AgentCli, AgentStatus};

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
