use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use chrono::Utc;
use hypersession_core::{
    DEFAULT_PROJECT_SCAN_DEPTH, DEFAULT_AGENT_CLI, DiscoveredProject, RestoreFailureInfo, Agent,
    AgentCli, AgentStatus, discover_projects, resolve_project,
};
use hypersession_terminal::{
    CliControlAction, DEFAULT_DIFF_MAX_BYTES, RestoreAgentRequest, SpawnAgentRequest,
    acquire_worktree_from_pool, branch_exists, checkout_existing_branch, checkout_new_branch,
    get_uncommitted_diff, remove_worktree, reset_worktree_branch, resolve_base_branch,
    resolve_git_metadata, slugify_branch_name, validate_branch_name,
};
use tracing::warn;
use uuid::Uuid;

use crate::{DaemonError, DaemonRuntime};

/// Curated list of short, memorable non-human fictional character names for auto-named Agents.
pub const DEFAULT_AGENT_NAMES: &[&str] = &[
    "Milou",
    "Paf",
    "Jack",
    "Groot",
    "Stitch",
    "Totoro",
    "Dobby",
    "Snoopy",
    "Baloo",
    "Pika",
    "Scooby",
    "Dumbo",
    "Bambi",
    "Tigrou",
    "Riri",
    "Fifi",
    "Loulou",
    "Scrat",
    "Sid",
    "Pingu",
];

/// Known baseline models for `agy` and `omp` merged with live `omp` IPC discovery.
const KNOWN_MODELS: &[&str] = &[
    // agy models
    "gemini-4-neon-high",
    "gemini-4-neon-xhigh",
    "gemini-4-neon-medium",
    "gemini-4-neon-low",
    "gemini-4-carbon-medium",
    "gemini-4-carbon-high",
    "gemini-4-carbon-low",
    "gemini-helium-high",
    "gemini-helium-xhigh",
    "gemini-helium-medium",
    "gemini-helium-low",
    "gemini-4-hydrogen-high",
    "gemini-4-hydrogen-xhigh",
    "gemini-4-hydrogen-medium",
    "gemini-4-hydrogen-low",
    "gemini-pro-orchestrator-neon",
    "gemini-pro-orchestrator",
    "claude-opus-5-5-low",
    "claude-opus-5-5-medium",
    "claude-opus-5-5-high",
    "claude-sonnet-5-5-low",
    "claude-sonnet-5-5-medium",
    "claude-sonnet-5-5-high",
    // omp aliases
    "anthropic/claude-sonnet-5-5",
    "anthropic/claude-opus-5-5",
];

#[derive(Debug, Clone)]
pub struct CreatedAgent {
    pub agent: Agent,
    pub base_branch: String,
}

#[derive(Debug, Clone)]
pub struct RestoreAgentParams {
    pub agent: Option<String>,
    pub resume_turn: Option<bool>,
    pub prompt: Option<String>,
    pub focus: bool,
}

impl Default for RestoreAgentParams {
    fn default() -> Self {
        Self {
            agent: None,
            resume_turn: None,
            prompt: None,
            focus: true,
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct BatchRestoreResult {
    pub restored: Vec<Agent>,
    pub failed: Vec<RestoreFailureInfo>,
}

#[derive(Debug, Clone)]
pub struct CreateAgentParams {
    pub project: String,
    pub cli: Option<AgentCli>,
    pub name: Option<String>,
    pub model: Option<String>,
    pub prompt: Option<String>,
    pub use_worktree: Option<bool>,
    pub branch_name: Option<String>,
    pub base_branch: Option<String>,
    pub focus: bool,
}

impl Default for CreateAgentParams {
    fn default() -> Self {
        Self {
            project: String::new(),
            cli: None,
            name: None,
            model: None,
            prompt: None,
            use_worktree: None,
            branch_name: None,
            base_branch: None,
            focus: true,
        }
    }
}

fn pick_random_index(len: usize) -> usize {
    debug_assert!(len > 0);
    (Uuid::new_v4().as_u128() % len as u128) as usize
}

fn pick_auto_agent_name(all_agents: &[Agent]) -> String {
    use std::collections::HashMap;

    let mut active_used: HashSet<String> = HashSet::new();
    let mut archived_last_used: HashMap<String, &str> = HashMap::new();

    for w in all_agents {
        let key = w.name.trim().to_lowercase();
        if key.is_empty() {
            continue;
        }
        if w.status == AgentStatus::Archived {
            let ts = w.updated_at.as_str();
            archived_last_used
                .entry(key)
                .and_modify(|existing| {
                    if ts > *existing {
                        *existing = ts;
                    }
                })
                .or_insert(ts);
        } else {
            active_used.insert(key);
        }
    }

    let available: Vec<&str> = DEFAULT_AGENT_NAMES
        .iter()
        .copied()
        .filter(|candidate| !active_used.contains(&candidate.to_lowercase()))
        .collect();

    if !available.is_empty() {
        let never_archived: Vec<&str> = available
            .iter()
            .copied()
            .filter(|candidate| !archived_last_used.contains_key(&candidate.to_lowercase()))
            .collect();
        if !never_archived.is_empty() {
            return never_archived[pick_random_index(never_archived.len())].to_string();
        }

        // All names have been used before: pick randomly from the least recently archived half
        // so recently closed or archived Agents are not immediately renamed the same.
        let mut by_age: Vec<(&str, &str)> = available
            .into_iter()
            .map(|candidate| {
                let ts = archived_last_used
                    .get(&candidate.to_lowercase())
                    .copied()
                    .unwrap_or("");
                (candidate, ts)
            })
            .collect();
        by_age.sort_by_key(|(_, ts)| *ts);
        let pool_len = (by_age.len() / 2).max(1);
        return by_age[pick_random_index(pool_len)].0.to_string();
    }

    let mut suffix: usize = 2;
    loop {
        let suffixed: Vec<String> = DEFAULT_AGENT_NAMES
            .iter()
            .map(|base| format!("{base}-{suffix}"))
            .filter(|candidate| !active_used.contains(&candidate.to_lowercase()))
            .collect();
        if !suffixed.is_empty() {
            let never_archived: Vec<&String> = suffixed
                .iter()
                .filter(|candidate| !archived_last_used.contains_key(&candidate.to_lowercase()))
                .collect();
            if !never_archived.is_empty() {
                return never_archived[pick_random_index(never_archived.len())].clone();
            }
            return suffixed[pick_random_index(suffixed.len())].clone();
        }
        suffix += 1;
    }
}

fn resolve_default_branch_name(repo_path: &Path, agent_name: &str) -> Result<String, DaemonError> {
    let slug = slugify_branch_name(agent_name);
    let base = format!("agent/{slug}");
    if !branch_exists(repo_path, &base)? {
        return Ok(base);
    }
    loop {
        let short_id = &Uuid::new_v4().simple().to_string()[..6];
        let candidate = format!("{base}-{short_id}");
        if !branch_exists(repo_path, &candidate)? {
            return Ok(candidate);
        }
    }
}

fn format_base_branch(base_ref: &str) -> String {
    base_ref
        .strip_prefix("refs/heads/")
        .unwrap_or(base_ref)
        .to_string()
}

fn canonical_or_raw(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

impl DaemonRuntime {
    /// Lists configured local git repositories, optionally filtered by a case-insensitive substring query.
    pub fn list_projects(
        &self,
        query: Option<&str>,
    ) -> Result<Vec<DiscoveredProject>, DaemonError> {
        let roots = self.project_roots();
        let projects = discover_projects(&roots, DEFAULT_PROJECT_SCAN_DEPTH);
        let Some(q) = query.map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(projects);
        };
        let lower = q.to_lowercase();
        Ok(projects
            .into_iter()
            .filter(|p| {
                p.name.to_lowercase().contains(&lower)
                    || p.path.to_string_lossy().to_lowercase().contains(&lower)
            })
            .collect())
    }

    /// Combines live model discovery from `AgentBackend` with the known
    /// `agy`/`omp` model catalog, deduplicated and optionally filtered by `query`.
    pub async fn list_models(&self, query: Option<&str>) -> Vec<String> {
        let mut combined = BTreeSet::new();

        if let Ok(agents) = self.store.list_agents(false)
            && let Ok(live_models) = self.backend.list_models(&agents).await
        {
            for model in live_models {
                let trimmed = model.trim();
                if !trimmed.is_empty() {
                    combined.insert(trimmed.to_string());
                }
            }
        }

        for model in KNOWN_MODELS {
            combined.insert((*model).to_string());
        }

        let needle = query
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_lowercase);

        combined
            .into_iter()
            .filter(|m| match &needle {
                Some(q) => m.to_lowercase().contains(q),
                None => true,
            })
            .collect()
    }

    /// Resolves `params.project`, acquires a reusable worktree from the sibling pool
    /// (clean unoccupied linked sibling -> clean unoccupied main checkout -> new `<base>-N` slot)
    /// unless `use_worktree == Some(false)`, launches a Kitty tab running `agy` or `omp`,
    /// inserts the Agent in SQLite, and shifts Focus when `params.focus` is true.
    pub async fn create_agent(&self, params: CreateAgentParams) -> Result<Agent, DaemonError> {
        self.create_agent_detailed(params).await.map(|c| c.agent)
    }

    /// Same as [`create_agent`](Self::create_agent), returning the resolved `base_branch`
    /// alongside the persisted `Agent`.
    pub async fn create_agent_detailed(
        &self,
        params: CreateAgentParams,
    ) -> Result<CreatedAgent, DaemonError> {
        let roots = self.project_roots();
        let projects = discover_projects(&roots, DEFAULT_PROJECT_SCAN_DEPTH);
        let project = resolve_project(&params.project, &projects)?;
        let repo_path = canonical_or_raw(&project.path);

        let all_agents = self.store.list_agents(true)?;
        let occupied_paths: HashSet<PathBuf> = all_agents
            .iter()
            .filter(|w| w.status != AgentStatus::Archived)
            .map(|w| canonical_or_raw(w.worktree_path.as_deref().unwrap_or(&w.repo_path)))
            .collect();

        let explicit_model = params
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let (default_cli, default_model) = if params.cli.is_none() || explicit_model.is_none() {
            self.store.load_default_agent_settings()?
        } else {
            (None, None)
        };
        let cli = params.cli.or(default_cli).unwrap_or(DEFAULT_AGENT_CLI);
        let model = explicit_model.or(default_model);

        let use_pool = params.use_worktree.unwrap_or(true);
        let agent_name = params
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| pick_auto_agent_name(&all_agents));

        let (worktree_path, branch_name, base_ref, created_new_worktree) = if use_pool {
            let branch = match params
                .branch_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(explicit) => {
                    validate_branch_name(explicit)?;
                    explicit.to_string()
                }
                None => resolve_default_branch_name(&repo_path, &agent_name)?,
            };
            let acquired = acquire_worktree_from_pool(
                &repo_path,
                &occupied_paths,
                &branch,
                params.base_branch.as_deref(),
            )?;
            (
                acquired.worktree_path,
                Some(acquired.branch),
                acquired.base_ref,
                acquired.created_new,
            )
        } else {
            let explicit_branch = params
                .branch_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let explicit_base = params
                .base_branch
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            match explicit_branch {
                Some(explicit) => {
                    validate_branch_name(explicit)?;
                    let current_branch =
                        resolve_git_metadata(&repo_path).and_then(|m| m.branch_name);
                    let branch_ref = format!("refs/heads/{explicit}");
                    let same_as_branch = match explicit_base {
                        None => true,
                        Some(base) => base == explicit || base == branch_ref,
                    };
                    let base_ref = if current_branch.as_deref() == Some(explicit) {
                        if let Some(base) = explicit_base {
                            resolve_base_branch(&repo_path, Some(base))?
                        } else {
                            branch_ref
                        }
                    } else if branch_exists(&repo_path, explicit)? && same_as_branch {
                        checkout_existing_branch(&repo_path, explicit)?;
                        branch_ref
                    } else {
                        let resolved = resolve_base_branch(&repo_path, explicit_base)?;
                        checkout_new_branch(&repo_path, explicit, &resolved)?;
                        resolved
                    };
                    (None, Some(explicit.to_string()), base_ref, false)
                }
                None => {
                    let base_ref = resolve_base_branch(&repo_path, explicit_base)?;
                    let current_branch =
                        resolve_git_metadata(&repo_path).and_then(|m| m.branch_name);
                    (None, current_branch, base_ref, false)
                }
            }
        };
        let base_branch = format_base_branch(&base_ref);

        let launch_cwd = worktree_path.as_deref().unwrap_or(&repo_path);
        let spawn_req = SpawnAgentRequest {
            cli,
            cwd: launch_cwd.to_path_buf(),
            name: Some(agent_name.clone()),
            model: model.clone(),
            prompt: params.prompt.clone(),
        };
        let handle = match self.backend.spawn_agent(&spawn_req).await {
            Ok(h) => h,
            Err(err) => {
                // Only clean up a brand-new empty slot on launch failure; never delete pooled worktrees.
                if created_new_worktree
                    && let Some(wt) = &worktree_path
                {
                    let _ = remove_worktree(&repo_path, wt, false);
                }
                return Err(DaemonError::Transport(err));
            }
        };
        let now = Utc::now().to_rfc3339();
        let id = format!("{}-{}", cli.as_str(), Uuid::new_v4().simple());
        let status = if params
            .prompt
            .as_deref()
            .is_some_and(|p| !p.trim().is_empty())
        {
            AgentStatus::Running
        } else {
            AgentStatus::Idle
        };

        let agent = Agent {
            id: id.clone(),
            cli,
            name: agent_name,
            adopted: false,
            pid: handle.pid,
            proc_start_time: handle.proc_start_time,
            kitty_socket: handle.kitty_socket,
            kitty_window_id: handle.kitty_window_id,
            session_id: handle.session_id,
            session_name: None,
            transcript_path: handle.transcript_path,
            repo_path,
            worktree_path,
            branch_name,
            model,
            status,
            previous_status: None,
            attention_since: None,
            last_summary: None,
            needs_from_user: None,
            pending_question: None,
            last_turn_source: None,
            last_cursor: None,
            created_at: now.clone(),
            updated_at: now,
        };

        self.store.upsert_agent(&agent)?;

        if params.focus {
            self.store.set_focus(Some(&agent.id))?;
            self.backend.present_agent(&agent).await?;
        }

        self.notify_changed();
        Ok(CreatedAgent {
            agent,
            base_branch,
        })
    }

    /// Returns concise git status and truncated uncommitted diff for an Agent's worktree/repo.
    pub fn get_agent_diff(
        &self,
        agent_id: &str,
        max_bytes: usize,
    ) -> Result<String, DaemonError> {
        let agent = self
            .store
            .get_agent(agent_id)?
            .ok_or_else(|| DaemonError::AgentNotFound(agent_id.to_string()))?;
        let target = agent.worktree_path.as_deref().unwrap_or(&agent.repo_path);
        let budget = if max_bytes == 0 {
            DEFAULT_DIFF_MAX_BYTES
        } else {
            max_bytes
        };
        Ok(get_uncommitted_diff(target, budget)?)
    }

    /// Archives an Agent while closing its underlying terminal surface (best effort)
    /// and retaining its git worktree on disk in the reusable pool.
    /// Never auto-deletes worktrees, auto-merges branches, or deletes branches.
    pub async fn archive_agent(&self, agent_id: &str, _force: bool) -> Result<Agent, DaemonError> {
        let mut archived = self
            .store
            .get_agent(agent_id)?
            .ok_or_else(|| DaemonError::AgentNotFound(agent_id.to_string()))?;

        if archived.status == AgentStatus::Archived {
            return Ok(archived);
        }

        let now = Utc::now().to_rfc3339();
        self.bump_turn_generation(&archived.id);
        self.events.take_turn_source(archived.cli, archived.pid, None);
        crate::events::mark_agent_archived(&self.store, &mut archived, &now)?;

        // Also archive any pre-existing live sibling sharing the exact same (cli, kitty_socket, kitty_window_id)
        // so closing the Kitty window cannot flip a duplicate row into `Interrupted`.
        for mut sibling in self.store.list_agents(false)? {
            if sibling.id != archived.id
                && sibling.status.is_live()
                && crate::identity::shares_live_surface(&sibling, &archived)
            {
                self.bump_turn_generation(&sibling.id);
                self.events.take_turn_source(sibling.cli, sibling.pid, None);
                crate::events::mark_agent_archived(&self.store, &mut sibling, &now)?;
            }
        }

        self.notify_changed();

        if let Err(err) = self.backend.close_agent(&archived).await {
            warn!(agent_id = %archived.id, %err, "failed to close agent surface during archive");
        }

        Ok(archived)
    }

    /// Recreates an Agent's branch on its existing worktree from a different local base branch
    /// via `git checkout [-f] -B <branch> <base_branch>`, updates `branch_name` in SQLite,
    /// dispatches `/clear` (`CliControlAction::Clear`), and notifies runtime subscribers.
    /// Refuses dirty worktrees unless `force` is true without modifying git state or clearing.
    pub async fn reset_agent_branch(
        &self,
        agent_id: Option<&str>,
        base_branch: &str,
        branch_name: Option<&str>,
        force: bool,
    ) -> Result<Agent, DaemonError> {
        let mut agent = self.resolve_target_agent(agent_id)?;
        crate::dispatch::ensure_agent_live(&agent)?;
        self.auto_focus_if_explicit(agent_id, &agent).await?;
        let target_path = agent.worktree_path.as_deref().unwrap_or(&agent.repo_path);
        let branch = branch_name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                agent
                    .branch_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| format!("agent/{}", slugify_branch_name(&agent.name)));

        reset_worktree_branch(target_path, &branch, base_branch, force)?;

        agent.branch_name = Some(branch);
        agent.updated_at = Utc::now().to_rfc3339();
        self.store.upsert_agent(&agent)?;
        self.notify_changed();

        self.control_agent_cli(Some(&agent.id), CliControlAction::Clear)
            .await?;

        Ok(agent)
    }

    /// Returns all currently `Interrupted` Agents.
    pub fn list_stopped_agents(&self) -> Result<Vec<Agent>, DaemonError> {
        Ok(self
            .store
            .list_agents(false)?
            .into_iter()
            .filter(|a| a.status == AgentStatus::Interrupted)
            .collect())
    }

    fn resolve_agent_by_id_or_name(&self, reference: &str) -> Result<Agent, DaemonError> {
        let needle = reference.trim();
        if needle.is_empty() {
            return Err(DaemonError::InvalidInput(
                "agent identifier or name is required".to_string(),
            ));
        }
        if let Some(found) = self.store.get_agent(needle)? {
            return Ok(found);
        }
        let lower = needle.to_lowercase();
        let all = self.store.list_agents(true)?;
        if let Some(found) = all.iter().find(|a| {
            a.status == AgentStatus::Interrupted && a.name.to_lowercase() == lower
        }) {
            return Ok(found.clone());
        }
        all.into_iter()
            .find(|a| a.name.to_lowercase() == lower)
            .ok_or_else(|| DaemonError::AgentNotFound(needle.to_string()))
    }

    /// Restores a single `Interrupted` Agent in place, keeping its ID, name, worktree, branch,
    /// and history. Validates that the Agent is `Interrupted` and its working directory exists.
    pub async fn restore_agent(&self, params: RestoreAgentParams) -> Result<Agent, DaemonError> {
        let target_ref = params
            .agent
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                DaemonError::InvalidInput("agent identifier or name is required".to_string())
            })?;
        let mut agent = self.resolve_agent_by_id_or_name(target_ref)?;
        if agent.status != AgentStatus::Interrupted {
            return Err(DaemonError::InvalidInput(format!(
                "agent '{}' is {} (expected interrupted)",
                agent.id,
                agent.status.as_str()
            )));
        }

        let cwd = agent
            .worktree_path
            .as_deref()
            .unwrap_or(&agent.repo_path)
            .to_path_buf();
        if !cwd.is_dir() {
            return Err(DaemonError::InvalidInput(format!(
                "working directory does not exist for agent '{}': {}",
                agent.name,
                cwd.display()
            )));
        }

        let effective_resume_turn = params
            .resume_turn
            .unwrap_or_else(|| matches!(agent.previous_status, Some(AgentStatus::Running)));
        let req = RestoreAgentRequest {
            cli: agent.cli,
            cwd,
            name: Some(agent.name.clone()),
            model: agent.model.clone(),
            session_id: agent.session_id.clone(),
            resume_turn: effective_resume_turn,
            prompt: if effective_resume_turn {
                params.prompt.clone()
            } else {
                None
            },
        };

        let handle = self.backend.restore_agent(&req).await?;

        agent.pid = handle.pid;
        agent.proc_start_time = handle.proc_start_time;
        agent.kitty_socket = handle.kitty_socket;
        agent.kitty_window_id = handle.kitty_window_id;
        if handle.session_id.is_some() {
            agent.session_id = handle.session_id;
        }
        if handle.transcript_path.is_some() {
            agent.transcript_path = handle.transcript_path;
        }
        agent.status = if effective_resume_turn {
            AgentStatus::Running
        } else {
            AgentStatus::Idle
        };
        agent.previous_status = None;
        agent.pending_question = None;
        agent.needs_from_user = None;
        agent.updated_at = Utc::now().to_rfc3339();

        self.store.upsert_agent(&agent)?;

        if params.focus {
            self.store.set_focus(Some(&agent.id))?;
            self.backend.present_agent(&agent).await?;
        }

        self.notify_changed();
        Ok(agent)
    }

    /// Restores all currently `Interrupted` Agents without shifting Focus.
    /// Individual failures are collected without aborting valid Agents.
    pub async fn restore_all_interrupted(
        &self,
        resume_turn: Option<bool>,
        prompt: Option<&str>,
    ) -> Result<BatchRestoreResult, DaemonError> {
        let stopped = self.list_stopped_agents()?;
        let mut result = BatchRestoreResult::default();
        for agent in stopped {
            let params = RestoreAgentParams {
                agent: Some(agent.id.clone()),
                resume_turn,
                prompt: prompt.map(str::to_string),
                focus: false,
            };
            match self.restore_agent(params).await {
                Ok(restored) => result.restored.push(restored),
                Err(err) => result.failed.push(RestoreFailureInfo {
                    agent_id: agent.id,
                    name: agent.name,
                    error: err.to_string(),
                }),
            }
        }
        Ok(result)
    }
}
