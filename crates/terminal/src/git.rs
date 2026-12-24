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

/// Creates a sibling git worktree at `worktree_path` on a new validated `branch`.
pub fn create_worktree(
    repo_path: &Path,
    worktree_path: &Path,
    branch: &str,
) -> Result<WorktreeInfo, GitError> {
    validate_branch_name(branch)?;
    if let Some(parent) = worktree_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let wt_str = worktree_path.to_string_lossy();
    run_git(repo_path, &["worktree", "add", "-b", branch, &wt_str])?;
    let resolved = std::fs::canonicalize(worktree_path).unwrap_or_else(|_| worktree_path.to_path_buf());
    Ok(WorktreeInfo {
        path: resolved,
        branch: branch.to_string(),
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
    let wt_root = std::fs::canonicalize(toplevel).unwrap_or_else(|_| PathBuf::from(toplevel));

    let repo_path = run_git(cwd, &["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .ok()
        .and_then(|raw| {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return None;
            }
            let common_dir =
                std::fs::canonicalize(trimmed).unwrap_or_else(|_| PathBuf::from(trimmed));
            if common_dir.file_name().and_then(|n| n.to_str()) == Some(".git") {
                common_dir
                    .parent()
                    .map(|p| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf()))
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
