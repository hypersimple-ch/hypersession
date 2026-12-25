use hypersession_core::{Agent, AgentCli};
use hypersession_terminal::DiscoveredAgent;

use crate::events::EventProcessor;

/// Identity attributes used to match discovered or registered processes against
/// persisted `Agent` rows across daemon modules.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AgentIdentity<'a> {
    pub cli: AgentCli,
    pub pid: u32,
    pub proc_start_time: Option<u64>,
    pub session_id: Option<&'a str>,
    pub kitty_socket: Option<&'a str>,
    pub kitty_window_id: Option<u64>,
}

impl<'a> AgentIdentity<'a> {
    pub(crate) fn from_discovered(discovered: &'a DiscoveredAgent) -> Self {
        Self {
            cli: discovered.cli,
            pid: discovered.pid,
            proc_start_time: discovered.proc_start_time,
            session_id: discovered.session_id.as_deref(),
            kitty_socket: discovered.kitty_socket.as_deref(),
            kitty_window_id: discovered.kitty_window_id,
        }
    }

    pub(crate) fn from_registered(
        cli: AgentCli,
        pid: u32,
        proc_start_time: Option<u64>,
        session_id: Option<&'a str>,
        kitty_socket: Option<&'a str>,
        kitty_window_id: Option<u64>,
    ) -> Self {
        Self {
            cli,
            pid,
            proc_start_time,
            session_id,
            kitty_socket,
            kitty_window_id,
        }
    }
}

/// Snapshot of a live agent's process/window handle taken before async liveness
/// discovery so stale dead verdicts are skipped if the handle changed concurrently.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct LiveHandleSnapshot {
    pub pid: u32,
    pub proc_start_time: Option<u64>,
    pub kitty_window_id: Option<u64>,
}

impl LiveHandleSnapshot {
    pub(crate) fn from_agent(agent: &Agent) -> Self {
        Self {
            pid: agent.pid,
            proc_start_time: agent.proc_start_time,
            kitty_window_id: agent.kitty_window_id,
        }
    }
}

/// Returns true when both agents belong to the same CLI and share a concrete
/// Kitty `(kitty_socket, kitty_window_id)` surface.
pub(crate) fn shares_live_surface(a: &Agent, b: &Agent) -> bool {
    a.cli == b.cli
        && a.kitty_socket.is_some()
        && a.kitty_socket == b.kitty_socket
        && a.kitty_window_id.is_some()
        && a.kitty_window_id == b.kitty_window_id
}

/// Finds a matching live agent by exact `(cli, pid)` with compatible `proc_start_time`,
/// falling back to `(cli, kitty_socket, kitty_window_id)` among live agents.
pub(crate) fn find_matching_live_idx(agents: &[Agent], id: &AgentIdentity<'_>) -> Option<usize> {
    if let Some(idx) = agents.iter().position(|w| {
        w.status.is_live()
            && w.cli == id.cli
            && w.pid == id.pid
            && (w.proc_start_time == id.proc_start_time
                || w.proc_start_time.is_none()
                || id.proc_start_time.is_none())
    }) {
        return Some(idx);
    }
    let (Some(sock), Some(wid)) = (id.kitty_socket, id.kitty_window_id) else {
        return None;
    };
    agents.iter().position(|w| {
        w.status.is_live()
            && w.cli == id.cli
            && w.kitty_socket.as_deref() == Some(sock)
            && w.kitty_window_id == Some(wid)
    })
}

/// Checks whether an incoming identity refers to an already-archived agent.
/// Requires `w.pid == id.pid` so a fresh agent started later in the same Kitty tab
/// after `/exit` is never blocked from adoption.
pub(crate) fn matches_archived(archived: &[Agent], id: &AgentIdentity<'_>) -> bool {
    archived.iter().any(|w| {
        w.cli == id.cli
            && w.pid == id.pid
            && match (w.proc_start_time, id.proc_start_time) {
                (Some(a), Some(b)) => a == b,
                _ => {
                    (w.session_id.is_some() && w.session_id.as_deref() == id.session_id)
                        || (w.kitty_socket.is_some()
                            && w.kitty_socket.as_deref() == id.kitty_socket
                            && w.kitty_window_id.is_some()
                            && w.kitty_window_id == id.kitty_window_id)
                }
            }
    })
}

/// Partitions agents into `(live, interrupted, archived)`.
pub(crate) fn partition_agents_by_lifecycle(
    agents: Vec<Agent>,
) -> (Vec<Agent>, Vec<Agent>, Vec<Agent>) {
    let mut live = Vec::new();
    let mut interrupted = Vec::new();
    let mut archived = Vec::new();
    for w in agents {
        match w.status {
            hypersession_core::AgentStatus::Archived => archived.push(w),
            hypersession_core::AgentStatus::Interrupted => interrupted.push(w),
            _ => live.push(w),
        }
    }
    (live, interrupted, archived)
}

/// Promotes a live agent's process identity when PID or `proc_start_time` changes.
///
/// - If `agent.pid != pid`, replaces both `pid` and `proc_start_time` (even if `None`),
///   rekeys any active turn source from `old_pid` to `pid`, and returns `true`.
/// - Else if `proc_start_time.is_some() && agent.proc_start_time != proc_start_time`,
///   replaces `agent.proc_start_time` and returns `true` (fixes stale `Some(...)` when
///   window fallback matches the same PID on PID reuse).
/// - Otherwise returns `false`.
pub(crate) fn promote_live_identity(
    agent: &mut Agent,
    pid: u32,
    proc_start_time: Option<u64>,
    events: &EventProcessor,
) -> bool {
    if agent.pid != pid {
        let old_pid = agent.pid;
        agent.pid = pid;
        agent.proc_start_time = proc_start_time;
        events.rekey_turn_source(agent.cli, old_pid, pid);
        true
    } else if proc_start_time.is_some() && agent.proc_start_time != proc_start_time {
        agent.proc_start_time = proc_start_time;
        true
    } else {
        false
    }
}
