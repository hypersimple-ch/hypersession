use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::process::Command;

use thiserror::Error;

pub const DEFAULT_DIFF_MAX_BYTES: usize = 8_000;
const TRUNCATION_NOTICE: &str = "\n... [diff truncated]";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeInfo {
    pub path: PathBuf,
    pub branch: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcquiredWorktree {
    /// `Some(path)` when using a linked worktree, or `None` when using the main checkout.
    pub worktree_path: Option<PathBuf>,
    /// Branch checked out for the Worker.
    pub branch: String,
    /// Local base ref used (`refs/heads/main`, `refs/heads/master`, `HEAD`, or explicit ref).
    pub base_ref: String,
    /// True when a new sibling `<base>-N` worktree slot was created on disk.
    pub created_new: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitMetadata {
    /// Canonical path to the main repository root (never a linked worktree).
    pub repo_path: PathBuf,
    /// Canonical path to the linked worktree, or `None` when inside the main checkout.
    pub worktree_path: Option<PathBuf>,
    /// Current branch name, or `None` when on detached HEAD or unavailable.
    pub branch_name: Option<String>,
}

#[derive(Debug, Error)]
pub enum GitError {
    #[error("invalid git branch name '{branch}': {reason}")]
    InvalidBranchName { branch: String, reason: String },
    #[error("worktree has uncommitted changes: {path}")]
    DirtyWorktree { path: PathBuf },
    #[error("branch '{branch}' is already checked out at {path}")]
    BranchAlreadyCheckedOut { branch: String, path: PathBuf },
    #[error("git command failed ({args}): {stderr}")]
    CommandFailed { args: String, stderr: String },
    #[error("failed to execute git: {0}")]
    Spawn(#[from] std::io::Error),
}

/// Validates a git branch name against ref formatting rules.
pub fn validate_branch_name(branch: &str) -> Result<(), GitError> {
    let invalid = |reason: &str| {
        Err(GitError::InvalidBranchName {
            branch: branch.to_string(),
            reason: reason.to_string(),
        })
    };

    if branch.is_empty() || branch.trim() != branch {
        return invalid("cannot be empty or have surrounding whitespace");
    }
    if branch.starts_with('-') {
        return invalid("cannot start with '-'");
    }
    if branch.starts_with('/') || branch.ends_with('/') {
        return invalid("cannot start or end with '/'");
    }
    if branch.ends_with('.') || branch.ends_with(".lock") {
        return invalid("cannot end with '.' or '.lock'");
    }
    if branch.contains("..") || branch.contains("//") || branch.contains("@{") {
        return invalid("cannot contain '..', '//', or '@{'");
    }
    if branch.chars().any(|c| {
        c.is_whitespace()
            || c.is_control()
            || matches!(c, '~' | '^' | ':' | '?' | '*' | '[' | '\\')
    }) {
        return invalid("contains disallowed git ref characters");
    }
    Ok(())
}

/// Converts an arbitrary human label into a valid lowercase git branch slug.
pub fn slugify_branch_name(label: &str) -> String {
    let mut slug = String::new();
    let mut prev_dash = false;
    for ch in label.trim().chars() {
        if ch.is_ascii_alphanumeric() {
            slug.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !slug.is_empty() && !prev_dash {
            slug.push('-');
            prev_dash = true;
        }
    }
    while slug.ends_with('-') {
        slug.pop();
    }
    if slug.is_empty() {
        "worker".to_string()
    } else {
        slug
    }
}

fn run_git(dir: &Path, args: &[&str]) -> Result<String, GitError> {
    let output = Command::new("git")
        .args(args)
        .current_dir(dir)
        .output()?;
    if !output.status.success() {
        return Err(GitError::CommandFailed {
            args: args.join(" "),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn canonical_or_raw(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Creates a sibling git worktree at `worktree_path` on a new validated `branch`.
pub fn create_worktree(
    repo_path: &Path,
    worktree_path: &Path,
    branch: &str,
) -> Result<WorktreeInfo, GitError> {
    create_worktree_from(repo_path, worktree_path, branch, None)
}

/// Creates a sibling git worktree at `worktree_path` on a new validated `branch`,
/// optionally branching from `base_ref`.
pub fn create_worktree_from(
    repo_path: &Path,
    worktree_path: &Path,
    branch: &str,
    base_ref: Option<&str>,
) -> Result<WorktreeInfo, GitError> {
    validate_branch_name(branch)?;
    if let Some(parent) = worktree_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let wt_str = worktree_path.to_string_lossy();
    match base_ref.map(str::trim).filter(|s| !s.is_empty()) {
        Some(base) => {
            run_git(repo_path, &["worktree", "add", "-b", branch, &wt_str, base])?;
        }
        None => {
            run_git(repo_path, &["worktree", "add", "-b", branch, &wt_str])?;
        }
    }
    let resolved = canonical_or_raw(worktree_path);
    Ok(WorktreeInfo {
        path: resolved,
        branch: branch.to_string(),
    })
}

/// Returns the `<base>` prefix for sibling worktree slot names.
/// Strips a trailing `-main` suffix from `<project>-main` directories and uses the
/// directory name directly for standard repositories.
pub fn worktree_base_name(repo_path: &Path) -> String {
    let canonical = canonical_or_raw(repo_path);
    let raw = canonical
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "repo".to_string());
    match raw.strip_suffix("-main") {
        Some(stripped) if !stripped.is_empty() => stripped.to_string(),
        _ => raw,
    }
}

/// Lists all git worktrees registered for `repo_path` along with their currently checked-out
/// local branch name (when not detached), using `git worktree list --porcelain`.
pub fn list_repo_worktrees_with_branches(
    repo_path: &Path,
) -> Result<Vec<(PathBuf, Option<String>)>, GitError> {
    let output = run_git(repo_path, &["worktree", "list", "--porcelain"])?;
    let mut entries = Vec::new();
    let mut current_path: Option<PathBuf> = None;
    let mut current_branch: Option<String> = None;

    for line in output.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            if let Some(path) = current_path.take() {
                entries.push((path, current_branch.take()));
            } else {
                current_branch = None;
            }
        } else if let Some(raw_path) = line.strip_prefix("worktree ") {
            if let Some(path) = current_path.take() {
                entries.push((path, current_branch.take()));
            }
            let p = raw_path.trim();
            if !p.is_empty() {
                current_path = Some(canonical_or_raw(Path::new(p)));
            }
            current_branch = None;
        } else if let Some(raw_ref) = line.strip_prefix("branch ") {
            let r = raw_ref.trim();
            if let Some(branch) = r.strip_prefix("refs/heads/") {
                current_branch = Some(branch.to_string());
            } else if !r.is_empty() {
                current_branch = Some(r.to_string());
            }
        }
    }
    if let Some(path) = current_path.take() {
        entries.push((path, current_branch.take()));
    }
    Ok(entries)
}

/// Lists all git worktrees registered for `repo_path` (including main and external worktrees)
/// using `git worktree list --porcelain`.
pub fn list_repo_worktrees(repo_path: &Path) -> Result<Vec<PathBuf>, GitError> {
    Ok(list_repo_worktrees_with_branches(repo_path)?
        .into_iter()
        .map(|(path, _)| path)
        .collect())
}

/// Computes the next available sibling worktree slot `<parent>/<base>-N`, choosing the
/// lowest positive integer `N` that neither exists on disk nor is registered as a git worktree.
pub fn next_worktree_slot_path(repo_path: &Path) -> Result<PathBuf, GitError> {
    let canonical = canonical_or_raw(repo_path);
    let parent = canonical.parent().unwrap_or_else(|| Path::new("."));
    let base = worktree_base_name(&canonical);
    let registered: HashSet<PathBuf> = list_repo_worktrees(&canonical)?.into_iter().collect();

    let mut n: usize = 1;
    loop {
        let candidate = parent.join(format!("{base}-{n}"));
        if !candidate.exists() && !registered.contains(&canonical_or_raw(&candidate)) {
            return Ok(candidate);
        }
        n += 1;
    }
}

/// Returns true if the local branch `refs/heads/<branch>` already exists in `repo_path`.
pub fn branch_exists(repo_path: &Path, branch: &str) -> Result<bool, GitError> {
    validate_branch_name(branch)?;
    let ref_name = format!("refs/heads/{branch}");
    Ok(run_git(repo_path, &["show-ref", "--verify", "--quiet", &ref_name]).is_ok())
}

/// Resolves the local base ref without ever running `git fetch`.
/// When `explicit` is provided, verifies it exists locally as a commit.
/// Otherwise resolves in order: `refs/heads/main`, `refs/heads/master`, `HEAD`.
pub fn resolve_base_branch(repo_path: &Path, explicit: Option<&str>) -> Result<String, GitError> {
    if let Some(raw) = explicit.map(str::trim).filter(|s| !s.is_empty()) {
        let verify_target = format!("{raw}^{{commit}}");
        run_git(repo_path, &["rev-parse", "--verify", "--quiet", &verify_target])?;
        return Ok(raw.to_string());
    }

    if run_git(
        repo_path,
        &["show-ref", "--verify", "--quiet", "refs/heads/main"],
    )
    .is_ok()
    {
        return Ok("refs/heads/main".to_string());
    }
    if run_git(
        repo_path,
        &["show-ref", "--verify", "--quiet", "refs/heads/master"],
    )
    .is_ok()
    {
        return Ok("refs/heads/master".to_string());
    }
    Ok("HEAD".to_string())
}

/// Verifies `worktree_path` is clean, then switches to a new/reset `branch` starting at `base_ref`
/// via `git checkout -B <branch> <base_ref>`.
pub fn checkout_new_branch(
    worktree_path: &Path,
    branch: &str,
    base_ref: &str,
) -> Result<(), GitError> {
    validate_branch_name(branch)?;
    if is_worktree_dirty(worktree_path)? {
        return Err(GitError::DirtyWorktree {
            path: worktree_path.to_path_buf(),
        });
    }
    run_git(worktree_path, &["checkout", "-B", branch, base_ref])?;
    Ok(())
}

/// Verifies `worktree_path` is clean, then switches to an existing local `branch`
/// via `git checkout <branch>`.
pub fn checkout_existing_branch(worktree_path: &Path, branch: &str) -> Result<(), GitError> {
    validate_branch_name(branch)?;
    if is_worktree_dirty(worktree_path)? {
        return Err(GitError::DirtyWorktree {
            path: worktree_path.to_path_buf(),
        });
    }
    run_git(worktree_path, &["checkout", branch])?;
    Ok(())
}

fn create_worktree_existing_branch(
    repo_path: &Path,
    worktree_path: &Path,
    branch: &str,
    reset_to_base: Option<&str>,
) -> Result<WorktreeInfo, GitError> {
    validate_branch_name(branch)?;
    if let Some(parent) = worktree_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let wt_str = worktree_path.to_string_lossy();
    match reset_to_base.map(str::trim).filter(|s| !s.is_empty()) {
        Some(base) => {
            run_git(repo_path, &["worktree", "add", "-B", branch, &wt_str, base])?;
        }
        None => {
            run_git(repo_path, &["worktree", "add", &wt_str, branch])?;
        }
    }
    let resolved = canonical_or_raw(worktree_path);
    Ok(WorktreeInfo {
        path: resolved,
        branch: branch.to_string(),
    })
}

/// Recreates `branch` on `worktree_path` starting from local `base_branch` via
/// `git checkout [-f] -B <branch> <base_branch>` without running `git fetch`.
/// Refuses dirty worktrees (staged, unstaged, or untracked) unless `force` is true.
pub fn reset_worktree_branch(
    worktree_path: &Path,
    branch: &str,
    base_branch: &str,
    force: bool,
) -> Result<(), GitError> {
    validate_branch_name(branch)?;
    let trimmed_base = base_branch.trim();
    if trimmed_base.is_empty() {
        return Err(GitError::InvalidBranchName {
            branch: base_branch.to_string(),
            reason: "base branch cannot be empty".to_string(),
        });
    }
    if !force && is_worktree_dirty(worktree_path)? {
        return Err(GitError::DirtyWorktree {
            path: worktree_path.to_path_buf(),
        });
    }
    let resolved_base = resolve_base_branch(worktree_path, Some(trimmed_base))?;
    if force {
        run_git(
            worktree_path,
            &["checkout", "-f", "-B", branch, &resolved_base],
        )?;
    } else {
        run_git(worktree_path, &["checkout", "-B", branch, &resolved_base])?;
    }
    Ok(())
}

/// Selects or creates a reusable worktree from the main repo's sibling pool.
/// Priority:
/// 1. First clean, unoccupied linked worktree in the same parent directory as `repo_path`.
/// 2. The main repository checkout if clean and unoccupied.
/// 3. A newly created sibling worktree slot `<parent>/<base>-N`.
///
/// External worktrees outside the main repository's parent directory are ignored.
pub fn acquire_worktree_from_pool(
    repo_path: &Path,
    occupied_paths: &HashSet<PathBuf>,
    branch: &str,
    explicit_base_branch: Option<&str>,
) -> Result<AcquiredWorktree, GitError> {
    validate_branch_name(branch)?;
    let canonical_repo = canonical_or_raw(repo_path);
    let parent = canonical_repo.parent();
    let explicit_base = explicit_base_branch
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let branch_ref = format!("refs/heads/{branch}");
    let same_as_branch = match explicit_base {
        None => true,
        Some(base) => base == branch || base == branch_ref,
    };
    let exists_locally = branch_exists(&canonical_repo, branch)?;
    let occupied: HashSet<PathBuf> = occupied_paths.iter().map(|p| canonical_or_raw(p)).collect();

    let worktrees = list_repo_worktrees_with_branches(&canonical_repo)?;
    let checked_out_at = worktrees
        .iter()
        .find(|(_, br)| br.as_deref() == Some(branch))
        .map(|(path, _)| path.clone());

    if let Some(holder) = checked_out_at {
        let in_pool = holder == canonical_repo || (holder.parent() == parent && holder.is_dir());
        if !in_pool || occupied.contains(&holder) {
            return Err(GitError::BranchAlreadyCheckedOut {
                branch: branch.to_string(),
                path: holder,
            });
        }
        if is_worktree_dirty(&holder).unwrap_or(true) {
            return Err(GitError::DirtyWorktree { path: holder });
        }
        let base_ref = if !same_as_branch {
            let resolved = resolve_base_branch(&canonical_repo, explicit_base)?;
            checkout_new_branch(&holder, branch, &resolved)?;
            resolved
        } else {
            branch_ref
        };
        return Ok(AcquiredWorktree {
            worktree_path: if holder == canonical_repo {
                None
            } else {
                Some(holder)
            },
            branch: branch.to_string(),
            base_ref,
            created_new: false,
        });
    }

    let checkout_existing = exists_locally && same_as_branch;
    let base_ref = if checkout_existing {
        branch_ref
    } else {
        resolve_base_branch(&canonical_repo, explicit_base)?
    };

    let sibling_linked: Vec<PathBuf> = worktrees
        .into_iter()
        .map(|(wt, _)| wt)
        .filter(|wt| wt != &canonical_repo && wt.parent() == parent && wt.is_dir())
        .collect();

    for wt in sibling_linked {
        if occupied.contains(&wt) {
            continue;
        }
        if is_worktree_dirty(&wt).unwrap_or(true) {
            continue;
        }
        if checkout_existing {
            checkout_existing_branch(&wt, branch)?;
        } else {
            checkout_new_branch(&wt, branch, &base_ref)?;
        }
        return Ok(AcquiredWorktree {
            worktree_path: Some(wt),
            branch: branch.to_string(),
            base_ref,
            created_new: false,
        });
    }

    if !occupied.contains(&canonical_repo) && !is_worktree_dirty(&canonical_repo).unwrap_or(true) {
        if checkout_existing {
            checkout_existing_branch(&canonical_repo, branch)?;
        } else {
            checkout_new_branch(&canonical_repo, branch, &base_ref)?;
        }
        return Ok(AcquiredWorktree {
            worktree_path: None,
            branch: branch.to_string(),
            base_ref,
            created_new: false,
        });
    }

    let slot_path = next_worktree_slot_path(&canonical_repo)?;
    let info = if checkout_existing {
        create_worktree_existing_branch(&canonical_repo, &slot_path, branch, None)?
    } else if exists_locally {
        create_worktree_existing_branch(&canonical_repo, &slot_path, branch, Some(&base_ref))?
    } else {
        create_worktree_from(&canonical_repo, &slot_path, branch, Some(&base_ref))?
    };
    Ok(AcquiredWorktree {
        worktree_path: Some(info.path),
        branch: info.branch,
        base_ref,
        created_new: true,
    })
}

/// Computes a deterministic sibling path for a new worktree next to `repo_path`.
pub fn sibling_worktree_path(repo_path: &Path, branch: &str) -> PathBuf {
    let canonical = std::fs::canonicalize(repo_path).unwrap_or_else(|_| repo_path.to_path_buf());
    let repo_name = canonical
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "repo".to_string());
    let suffix = slugify_branch_name(branch);
    let parent = canonical.parent().unwrap_or_else(|| Path::new("."));
    parent.join(format!("{repo_name}-wt-{suffix}"))
}

/// Returns true if the worktree/repo has any staged, unstaged, or untracked changes.
pub fn is_worktree_dirty(worktree_path: &Path) -> Result<bool, GitError> {
    let status = run_git(worktree_path, &["status", "--porcelain"])?;
    Ok(!status.trim().is_empty())
}

/// Retrieves uncommitted `git status --short` + `git diff HEAD` (falling back to
/// `git diff` on unborn repos), safely truncated to at most `max_bytes` UTF-8 bytes.
pub fn get_uncommitted_diff(worktree_path: &Path, max_bytes: usize) -> Result<String, GitError> {
    let status = run_git(worktree_path, &["status", "--short"])?;
    let status_trimmed = status.trim_end();

    let diff = run_git(worktree_path, &["diff", "HEAD"])
        .or_else(|_| run_git(worktree_path, &["diff"]))?;
    let diff_trimmed = diff.trim_end();

    if status_trimmed.is_empty() && diff_trimmed.is_empty() {
        return Ok("No uncommitted changes.".to_string());
    }

    let mut combined = String::new();
    if !status_trimmed.is_empty() {
        combined.push_str("Status:\n");
        combined.push_str(status_trimmed);
    }
    if !diff_trimmed.is_empty() {
        if !combined.is_empty() {
            combined.push_str("\n\n");
        }
        combined.push_str("Diff:\n");
        combined.push_str(diff_trimmed);
    }

    Ok(truncate_utf8_with_notice(&combined, max_bytes))
}

fn truncate_utf8_with_notice(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    if max_bytes == 0 {
        return String::new();
    }
    let notice = if max_bytes >= TRUNCATION_NOTICE.len() {
        TRUNCATION_NOTICE
    } else {
        ""
    };
    let budget = max_bytes - notice.len();
    let mut end = budget.min(text.len());
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + notice.len());
    out.push_str(&text[..end]);
    out.push_str(notice);
    out
}

/// Safely removes a git worktree without auto-merging or deleting its branch.
/// Refuses dirty worktrees unless `force` is true.
pub fn remove_worktree(
    repo_path: &Path,
    worktree_path: &Path,
    force: bool,
) -> Result<(), GitError> {
    if worktree_path.exists() && !force && is_worktree_dirty(worktree_path)? {
        return Err(GitError::DirtyWorktree {
            path: worktree_path.to_path_buf(),
        });
    }
    let wt_str = worktree_path.to_string_lossy();
    if force {
        run_git(repo_path, &["worktree", "remove", "--force", &wt_str])?;
    } else {
        run_git(repo_path, &["worktree", "remove", &wt_str])?;
    }
    Ok(())
}

/// Resolves the canonical main repository root, linked worktree path (when distinct from
/// the main repository root), and current branch name for `cwd`.
/// Returns `None` when `cwd` does not exist or is not inside a git work tree.
pub fn resolve_git_metadata(cwd: &Path) -> Option<GitMetadata> {
    if !cwd.is_dir() {
        return None;
    }

    let toplevel = run_git(cwd, &["rev-parse", "--show-toplevel"]).ok()?;
    let toplevel = toplevel.trim();
    if toplevel.is_empty() {
        return None;
    }
    let wt_root = canonical_or_raw(Path::new(toplevel));

    let repo_path = run_git(cwd, &["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .ok()
        .and_then(|raw| {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return None;
            }
            let common_dir = canonical_or_raw(Path::new(trimmed));
            if common_dir.file_name().and_then(|n| n.to_str()) == Some(".git") {
                common_dir.parent().map(canonical_or_raw)
            } else {
                None
            }
        })
        .unwrap_or_else(|| wt_root.clone());

    let worktree_path = if wt_root != repo_path {
        Some(wt_root)
    } else {
        None
    };

    let branch_name = run_git(cwd, &["branch", "--show-current"])
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    Some(GitMetadata {
        repo_path,
        worktree_path,
        branch_name,
    })
}
