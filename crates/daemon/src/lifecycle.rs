use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use chrono::Utc;
use hypersession_core::{
    DEFAULT_PROJECT_SCAN_DEPTH, DEFAULT_WORKER_CLI, DiscoveredProject, Worker, WorkerCli,
    WorkerStatus, discover_projects, resolve_project,
};
use hypersession_terminal::{
    CliControlAction, DEFAULT_DIFF_MAX_BYTES, SpawnWorkerRequest, acquire_worktree_from_pool,
    branch_exists, checkout_existing_branch, checkout_new_branch, get_uncommitted_diff,
    remove_worktree, reset_worktree_branch, resolve_base_branch, resolve_git_metadata,
    slugify_branch_name, validate_branch_name,
};
use tracing::warn;
use uuid::Uuid;

use crate::{DaemonError, DaemonRuntime};

/// Curated list of short, memorable non-human fictional character names for auto-named Workers.
pub const DEFAULT_WORKER_NAMES: &[&str] = &[
    "Milou",
    "Paf",
    "Jack",
    "Groot",
    "Stitch",
    "Totoro",
    "Gizmo",
    "Bmo",
    "Dobby",
    "Mushu",
    "Yoda",
    "Kirby",
    "Snoopy",
    "Nemo",
    "Simba",
    "Baloo",
    "Falkor",
    "Pika",
    "Toothless",
    "WallE",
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
pub struct CreatedWorker {
    pub worker: Worker,
    pub base_branch: String,
}

#[derive(Debug, Clone)]
pub struct CreateWorkerParams {
    pub project: String,
    pub cli: Option<WorkerCli>,
    pub name: Option<String>,
    pub model: Option<String>,
    pub prompt: Option<String>,
    pub use_worktree: Option<bool>,
    pub branch_name: Option<String>,
    pub base_branch: Option<String>,
    pub focus: bool,
}

impl Default for CreateWorkerParams {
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

fn pick_auto_worker_name(existing_workers: &[Worker]) -> String {
    let used: HashSet<String> = existing_workers
        .iter()
        .map(|w| w.name.trim().to_lowercase())
        .collect();
    for candidate in DEFAULT_WORKER_NAMES {
        if !used.contains(&candidate.to_lowercase()) {
            return (*candidate).to_string();
        }
    }
    let mut suffix: usize = 2;
    loop {
        for base in DEFAULT_WORKER_NAMES {
            let candidate = format!("{base}-{suffix}");
            if !used.contains(&candidate.to_lowercase()) {
                return candidate;
            }
        }
        suffix += 1;
    }
}

fn resolve_default_branch_name(repo_path: &Path, worker_name: &str) -> Result<String, DaemonError> {
    let slug = slugify_branch_name(worker_name);
    let base = format!("worker/{slug}");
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

    /// Combines live model discovery from `WorkerBackend` with the known
    /// `agy`/`omp` model catalog, deduplicated and optionally filtered by `query`.
    pub async fn list_models(&self, query: Option<&str>) -> Vec<String> {
        let mut combined = BTreeSet::new();

        if let Ok(workers) = self.store.list_workers(false)
            && let Ok(live_models) = self.backend.list_models(&workers).await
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
    /// inserts the Worker in SQLite, and shifts Focus when `params.focus` is true.
    pub async fn create_worker(&self, params: CreateWorkerParams) -> Result<Worker, DaemonError> {
        self.create_worker_detailed(params).await.map(|c| c.worker)
    }

    /// Same as [`create_worker`](Self::create_worker), returning the resolved `base_branch`
    /// alongside the persisted `Worker`.
    pub async fn create_worker_detailed(
        &self,
        params: CreateWorkerParams,
    ) -> Result<CreatedWorker, DaemonError> {
        let roots = self.project_roots();
        let projects = discover_projects(&roots, DEFAULT_PROJECT_SCAN_DEPTH);
        let project = resolve_project(&params.project, &projects)?;
        let repo_path = canonical_or_raw(&project.path);

        let existing_workers = self.store.list_workers(false)?;
        let occupied_paths: HashSet<PathBuf> = existing_workers
            .iter()
            .map(|w| canonical_or_raw(w.worktree_path.as_deref().unwrap_or(&w.repo_path)))
            .collect();

        let explicit_model = params
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let (default_cli, default_model) = if params.cli.is_none() || explicit_model.is_none() {
            self.store.load_default_worker_settings()?
        } else {
            (None, None)
        };
        let cli = params.cli.or(default_cli).unwrap_or(DEFAULT_WORKER_CLI);
        let model = explicit_model.or(default_model);

        let use_pool = params.use_worktree.unwrap_or(true);
        let worker_name = params
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| pick_auto_worker_name(&existing_workers));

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
                None => resolve_default_branch_name(&repo_path, &worker_name)?,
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
        let spawn_req = SpawnWorkerRequest {
            cli,
            cwd: launch_cwd.to_path_buf(),
            name: Some(worker_name.clone()),
            model: model.clone(),
            prompt: params.prompt.clone(),
        };
        let handle = match self.backend.spawn_worker(&spawn_req).await {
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
            WorkerStatus::Running
        } else {
            WorkerStatus::Idle
        };

        let worker = Worker {
            id: id.clone(),
            cli,
            name: worker_name,
            adopted: false,
            pid: handle.pid,
            proc_start_time: handle.proc_start_time,
            kitty_socket: handle.kitty_socket,
            kitty_window_id: handle.kitty_window_id,
            session_id: handle.session_id,
            transcript_path: handle.transcript_path,
            repo_path,
            worktree_path,
            branch_name,
            model,
            status,
            last_summary: None,
            needs_from_user: None,
            pending_question: None,
            last_turn_source: None,
            last_cursor: None,
            created_at: now.clone(),
            updated_at: now,
        };

        self.store.upsert_worker(&worker)?;

        if params.focus {
            self.store.set_focus(Some(&worker.id))?;
            let _ = self.store.remove_attention_for_worker(&worker.id)?;
            self.backend.present_worker(&worker).await?;
        }

        self.notify_changed();
        Ok(CreatedWorker {
            worker,
            base_branch,
        })
    }

    /// Returns concise git status and truncated uncommitted diff for a Worker's worktree/repo.
    pub fn get_worker_diff(
        &self,
        worker_id: &str,
        max_bytes: usize,
    ) -> Result<String, DaemonError> {
        let worker = self
            .store
            .get_worker(worker_id)?
            .ok_or_else(|| DaemonError::WorkerNotFound(worker_id.to_string()))?;
        let target = worker.worktree_path.as_deref().unwrap_or(&worker.repo_path);
        let budget = if max_bytes == 0 {
            DEFAULT_DIFF_MAX_BYTES
        } else {
            max_bytes
        };
        Ok(get_uncommitted_diff(target, budget)?)
    }

    /// Archives a Worker while closing its underlying terminal surface (best effort)
    /// and retaining its git worktree on disk in the reusable pool.
    /// Never auto-deletes worktrees, auto-merges branches, or deletes branches.
    pub async fn archive_worker(&self, worker_id: &str, _force: bool) -> Result<Worker, DaemonError> {
        let worker = self
            .store
            .get_worker(worker_id)?
            .ok_or_else(|| DaemonError::WorkerNotFound(worker_id.to_string()))?;

        if let Err(err) = self.backend.close_worker(&worker).await {
            warn!(worker_id = %worker.id, %err, "failed to close worker surface during archive");
        }

        let mut archived = worker;
        archived.status = WorkerStatus::Archived;
        archived.pending_question = None;
        archived.updated_at = Utc::now().to_rfc3339();
        self.store.upsert_worker(&archived)?;
        let _ = self.store.remove_attention_for_worker(&archived.id)?;
        if self.store.get_focus()?.as_deref() == Some(archived.id.as_str()) {
            self.store.set_focus(None)?;
        }
        self.notify_changed();
        Ok(archived)
    }

    /// Recreates a Worker's branch on its existing worktree from a different local base branch
    /// via `git checkout [-f] -B <branch> <base_branch>`, updates `branch_name` in SQLite,
    /// dispatches `/clear` (`CliControlAction::Clear`), and notifies runtime subscribers.
    /// Refuses dirty worktrees unless `force` is true without modifying git state or clearing.
    pub async fn reset_worker_branch(
        &self,
        worker_id: Option<&str>,
        base_branch: &str,
        branch_name: Option<&str>,
        force: bool,
    ) -> Result<Worker, DaemonError> {
        let mut worker = self.resolve_target_worker(worker_id)?;
        let target_path = worker.worktree_path.as_deref().unwrap_or(&worker.repo_path);
        let branch = branch_name
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                worker
                    .branch_name
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            })
            .unwrap_or_else(|| format!("worker/{}", slugify_branch_name(&worker.name)));

        reset_worktree_branch(target_path, &branch, base_branch, force)?;

        worker.branch_name = Some(branch);
        worker.updated_at = Utc::now().to_rfc3339();
        self.store.upsert_worker(&worker)?;
        self.notify_changed();

        self.control_worker_cli(Some(&worker.id), CliControlAction::Clear)
            .await?;

        Ok(worker)
    }
}
