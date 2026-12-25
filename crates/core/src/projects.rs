use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

pub const DEFAULT_PROJECT_SCAN_DEPTH: usize = 3;

const SKIPPED_DIRS: &[&str] = &[
    ".git",
    "node_modules",
    "target",
    "dist",
    "build",
    "vendor",
    ".next",
    ".nuxt",
    ".cache",
    ".venv",
    "__pycache__",
    ".cargo",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredProject {
    pub name: String,
    pub path: PathBuf,
    pub is_git_repo: bool,
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ProjectResolveError {
    #[error("project query cannot be empty")]
    EmptyQuery,
    #[error("no project found matching '{query}'")]
    NotFound { query: String },
    #[error("project query '{query}' is ambiguous; matches: {}", candidates.join(", "))]
    Ambiguous {
        query: String,
        candidates: Vec<String>,
    },
}

fn is_git_repo(dir: &Path) -> bool {
    dir.join(".git").is_dir()
}

fn should_skip_dir(name: &str) -> bool {
    name.starts_with('.') || SKIPPED_DIRS.contains(&name)
}

fn canonical_or_raw(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

pub fn project_name(path: &Path) -> String {
    let dir_name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().into_owned());
    if let Some(base) = dir_name.strip_suffix("-main")
        && !base.is_empty()
        && let Some(parent_name) = path
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
        && parent_name == base
    {
        return base.to_string();
    }
    dir_name
}

/// Resolves up to `limit` distinct, currently existing project names from
/// `repo_paths` (preserving input recency order), skipping missing directories
/// and deduplicating by canonical path and case-insensitive project name.
pub fn resolve_recent_project_names(repo_paths: &[PathBuf], limit: usize) -> Vec<String> {
    if limit == 0 {
        return Vec::new();
    }
    let mut seen_paths = HashSet::new();
    let mut seen_names = HashSet::new();
    let mut names = Vec::with_capacity(limit);
    for path in repo_paths {
        if !path.is_dir() {
            continue;
        }
        let canonical = canonical_or_raw(path);
        if !seen_paths.insert(canonical.clone()) {
            continue;
        }
        let name = project_name(&canonical);
        let trimmed = name.trim();
        if trimmed.is_empty() {
            continue;
        }
        if !seen_names.insert(trimmed.to_lowercase()) {
            continue;
        }
        names.push(trimmed.to_string());
        if names.len() >= limit {
            break;
        }
    }
    names
}

/// Scans configured `roots` up to `max_depth` for local git repositories,
/// skipping hidden directories and common dependency/build caches.
pub fn discover_projects(roots: &[PathBuf], max_depth: usize) -> Vec<DiscoveredProject> {
    let mut seen = HashSet::new();
    let mut results = Vec::new();

    for root in roots {
        walk_projects(root, 0, max_depth, &mut seen, &mut results);
    }

    results.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then_with(|| a.path.cmp(&b.path))
    });
    results
}

fn walk_projects(
    dir: &Path,
    depth: usize,
    max_depth: usize,
    seen: &mut HashSet<PathBuf>,
    results: &mut Vec<DiscoveredProject>,
) {
    let Ok(meta) = std::fs::metadata(dir) else {
        return;
    };
    if !meta.is_dir() {
        return;
    }

    let resolved = canonical_or_raw(dir);
    if seen.contains(&resolved) {
        return;
    }

    if is_git_repo(&resolved) {
        seen.insert(resolved.clone());
        results.push(DiscoveredProject {
            name: project_name(&resolved),
            path: resolved,
            is_git_repo: true,
        });
        return;
    }

    // Linked git worktrees store `.git` as a file; exclude them and do not descend inside them.
    if resolved.join(".git").is_file() {
        return;
    }

    if depth >= max_depth {
        return;
    }

    let Ok(entries) = std::fs::read_dir(&resolved) else {
        return;
    };

    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if should_skip_dir(&name_str) {
            continue;
        }
        walk_projects(&entry.path(), depth + 1, max_depth, seen, results);
    }
}

/// Fuzzy-resolves a repository query by absolute path, exact name, prefix, or substring.
/// Returns an error with candidate names when multiple projects match equally well.
pub fn resolve_project(
    query: &str,
    projects: &[DiscoveredProject],
) -> Result<DiscoveredProject, ProjectResolveError> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Err(ProjectResolveError::EmptyQuery);
    }

    let query_path = Path::new(trimmed);
    if query_path.is_absolute() && query_path.is_dir() {
        let resolved = canonical_or_raw(query_path);
        if let Some(existing) = projects.iter().find(|p| canonical_or_raw(&p.path) == resolved) {
            return Ok(existing.clone());
        }
        return Ok(DiscoveredProject {
            name: project_name(&resolved),
            path: resolved.clone(),
            is_git_repo: is_git_repo(&resolved),
        });
    }

    let lower = trimmed.to_lowercase();

    // 1. Exact name match (case-insensitive)
    if let Some(hit) = unique_or_ambiguous(
        trimmed,
        projects
            .iter()
            .filter(|p| p.name.to_lowercase() == lower)
            .collect(),
    )? {
        return Ok(hit);
    }

    // 2. Name prefix match (case-insensitive)
    if let Some(hit) = unique_or_ambiguous(
        trimmed,
        projects
            .iter()
            .filter(|p| p.name.to_lowercase().starts_with(&lower))
            .collect(),
    )? {
        return Ok(hit);
    }

    // 3. Name substring match (case-insensitive)
    if let Some(hit) = unique_or_ambiguous(
        trimmed,
        projects
            .iter()
            .filter(|p| p.name.to_lowercase().contains(&lower))
            .collect(),
    )? {
        return Ok(hit);
    }

    // 4. Full path substring match (case-insensitive)
    if let Some(hit) = unique_or_ambiguous(
        trimmed,
        projects
            .iter()
            .filter(|p| p.path.to_string_lossy().to_lowercase().contains(&lower))
            .collect(),
    )? {
        return Ok(hit);
    }

    Err(ProjectResolveError::NotFound {
        query: trimmed.to_string(),
    })
}

fn unique_or_ambiguous(
    query: &str,
    matches: Vec<&DiscoveredProject>,
) -> Result<Option<DiscoveredProject>, ProjectResolveError> {
    match matches.len() {
        0 => Ok(None),
        1 => Ok(Some(matches[0].clone())),
        _ => {
            let mut candidates: Vec<String> = matches.iter().map(|p| p.name.clone()).collect();
            candidates.sort();
            Err(ProjectResolveError::Ambiguous {
                query: query.to_string(),
                candidates,
            })
        }
    }
}
